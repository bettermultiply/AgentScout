#include <linux/bpf.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_endian.h>

#define AF_INET 2
#define AF_INET6 10
#define SOCK_STREAM 1
#define SOCK_DGRAM 2
#define TCP_CLOSE 7
#define UDP 17
#define IPV4_LOOPBACK bpf_htonl(0x7f000001)

struct address { __u32 words[4]; };
struct endpoint {
    struct address ip;
    __u16 port;
    __u16 family;
};
struct connection {
    struct address source;
    struct endpoint destination;
    __u16 source_port;
    __u16 pad;
};
struct original {
    struct endpoint destination;
    __u32 pad;
    __u64 cgroup_id;
};
struct command_state {
    __u64 environment;
    __u32 denied;
    __u32 pad;
};
enum { ALLOW, RESTRICTED, DENY };

#define MAP(name, kind, capacity, k, v) \
    struct { __uint(type, kind); __uint(max_entries, capacity); \
             __type(key, k); __type(value, v); } name SEC(".maps")

MAP(proxy_ports, BPF_MAP_TYPE_ARRAY, 2, __u32, __u16);
MAP(pending_connect_map, BPF_MAP_TYPE_LRU_HASH, 8192, __u64, struct original);
MAP(conn_meta_map, BPF_MAP_TYPE_LRU_HASH, 8192, struct connection, struct original);
MAP(cmd_net_state, BPF_MAP_TYPE_HASH, 4096, __u64, struct command_state);
MAP(env_net_mode, BPF_MAP_TYPE_HASH, 1024, __u64, __u32);
MAP(resolvers, BPF_MAP_TYPE_HASH, 64, struct endpoint, __u8);
MAP(holder_cgroups, BPF_MAP_TYPE_HASH, 1024, __u64, __u8);
MAP(udp_owners, BPF_MAP_TYPE_LRU_HASH, 8192, __u64, __u64);

/* The verifier requires separate 32-bit accesses to context IPv6 words. */
static __always_inline void read_context_ip6(struct address *ip, const volatile __u32 *words)
{
    ip->words[0] = words[0];
    ip->words[1] = words[1];
    ip->words[2] = words[2];
    ip->words[3] = words[3];
}

static __always_inline int mapped(const struct address *ip)
{
    return !ip->words[0] && !ip->words[1] && ip->words[2] == bpf_htonl(0xffff);
}

static __always_inline void normalize(struct endpoint *endpoint)
{
    if (endpoint->family == AF_INET6 && mapped(&endpoint->ip)) {
        __u32 ipv4 = endpoint->ip.words[3];
        endpoint->ip = (struct address) { .words = { ipv4 } };
        endpoint->family = AF_INET;
    }
}

static __always_inline int redirect(struct bpf_sock_addr *ctx, __u16 family, int connect)
{
    __u64 group = bpf_get_current_cgroup_id();
    if (bpf_map_lookup_elem(&holder_cgroups, &group))
        return 1;
    struct command_state *command = bpf_map_lookup_elem(&cmd_net_state, &group);
    __u64 environment = command ? command->environment : group;
    __u32 *mode = bpf_map_lookup_elem(&env_net_mode, &environment);
    if (!mode)
        return 0;

    struct original original = {
        .cgroup_id = group,
        .destination = { .family = family, .port = (__u16) ctx->user_port },
    };
    if (family == AF_INET)
        original.destination.ip.words[0] = ctx->user_ip4;
    else
        read_context_ip6(&original.destination.ip, ctx->user_ip6);
    normalize(&original.destination);

    if (ctx->type == SOCK_DGRAM) {
        if (*mode == DENY) {
            if (command)
                command->denied = 1;
            return 0;
        }
        if (*mode != ALLOW && (original.destination.port != bpf_htons(53)
            || !bpf_map_lookup_elem(&resolvers, &original.destination)))
            return 0;
        __u64 cookie = bpf_get_socket_cookie(ctx);
        return cookie && !bpf_map_update_elem(&udp_owners, &cookie, &environment, BPF_ANY);
    }
    if (!connect || ctx->type != SOCK_STREAM)
        return 0;
    __u32 index = original.destination.family == AF_INET ? 0 : 1;
    __u16 *port = bpf_map_lookup_elem(&proxy_ports, &index);
    if (!port || !*port)
        return 0;
    __u64 cookie = bpf_get_socket_cookie(ctx);
    if (!cookie || bpf_map_update_elem(&pending_connect_map, &cookie, &original, BPF_ANY))
        return 0;
    ctx->user_port = *port;
    if (family == AF_INET) {
        ctx->user_ip4 = IPV4_LOOPBACK;
    } else {
        volatile __u32 *words = ctx->user_ip6;
        words[0] = 0;
        words[1] = 0;
        words[2] = index ? 0 : bpf_htonl(0xffff);
        words[3] = index ? bpf_htonl(1) : IPV4_LOOPBACK;
    }
    return 1;
}

SEC("cgroup/connect4") int net_connect4(struct bpf_sock_addr *ctx) { return redirect(ctx, AF_INET, 1); }
SEC("cgroup/connect6") int net_connect6(struct bpf_sock_addr *ctx) { return redirect(ctx, AF_INET6, 1); }
SEC("cgroup/sendmsg4") int net_sendmsg4(struct bpf_sock_addr *ctx) { return redirect(ctx, AF_INET, 0); }
SEC("cgroup/sendmsg6") int net_sendmsg6(struct bpf_sock_addr *ctx) { return redirect(ctx, AF_INET6, 0); }

/* Connected UDP sends can skip the socket-address SENDMSG hook. Recheck the
 * current environment policy at packet egress, including after bg migration. */
SEC("cgroup_skb/egress") int net_egress(struct __sk_buff *skb)
{
    struct bpf_sock *sk = skb->sk;
    if (!sk)
        return 1;
    sk = bpf_sk_fullsock(sk);
    if (!sk || sk->protocol != UDP)
        return 1;
    __u64 group = bpf_skb_cgroup_id(skb);
    if (bpf_map_lookup_elem(&holder_cgroups, &group))
        return 1;
    __u64 cookie = bpf_get_socket_cookie(skb);
    __u64 *owner = bpf_map_lookup_elem(&udp_owners, &cookie);
    struct command_state *command = bpf_map_lookup_elem(&cmd_net_state, &group);
    __u64 environment = command ? command->environment : (owner ? *owner : group);
    __u32 *mode = bpf_map_lookup_elem(&env_net_mode, &environment);
    if (!mode)
        return 0;
    if (*mode == ALLOW)
        return 1;
    if (*mode == DENY) {
        if (command)
            command->denied = 1;
        return 0;
    }
    struct endpoint endpoint = {};
    __u32 offset;
    __u8 first;
    if (bpf_skb_load_bytes(skb, 0, &first, 1))
        return 0;
    if (first >> 4 == 4) {
        endpoint.family = AF_INET;
        offset = (first & 15) * 4;
        if (offset < 20 || bpf_skb_load_bytes(skb, 16, &endpoint.ip, 4))
            return 0;
    } else if (first >> 4 == 6) {
        __u8 next;
        endpoint.family = AF_INET6;
        offset = 40;
        if (bpf_skb_load_bytes(skb, 6, &next, 1) || next != UDP
            || bpf_skb_load_bytes(skb, 24, &endpoint.ip, 16))
            return 0;
    } else {
        return 0;
    }
    if (bpf_skb_load_bytes(skb, offset + 2, &endpoint.port, 2))
        return 0;
    return endpoint.port == bpf_htons(53) && bpf_map_lookup_elem(&resolvers, &endpoint);
}

SEC("sockops") int net_sockops(struct bpf_sock_ops *ctx)
{
    if (ctx->op != BPF_SOCK_OPS_ACTIVE_ESTABLISHED_CB && ctx->op != BPF_SOCK_OPS_STATE_CB)
        return 1;
    __u64 cookie = bpf_get_socket_cookie(ctx);
    struct connection flow = {
        .destination = {
            .family = ctx->family,
            .port = (__u16) bpf_ntohl(ctx->remote_port),
        },
        .source_port = (__u16) ctx->local_port,
    };
    flow.destination.port = bpf_htons(flow.destination.port);
    if (ctx->family == AF_INET) {
        flow.source.words[0] = ctx->local_ip4;
        flow.destination.ip.words[0] = ctx->remote_ip4;
    } else if (ctx->family == AF_INET6) {
        read_context_ip6(&flow.source, ctx->local_ip6);
        read_context_ip6(&flow.destination.ip, ctx->remote_ip6);
        normalize(&flow.destination);
        if (flow.destination.family == AF_INET) {
            __u32 ipv4 = flow.source.words[3];
            flow.source = (struct address) { .words = { ipv4 } };
        }
    } else {
        return 1;
    }
    if (ctx->op == BPF_SOCK_OPS_ACTIVE_ESTABLISHED_CB) {
        struct original *original = bpf_map_lookup_elem(&pending_connect_map, &cookie);
        if (original) {
            if (!bpf_sock_ops_cb_flags_set(ctx, BPF_SOCK_OPS_STATE_CB_FLAG))
                bpf_map_update_elem(&conn_meta_map, &flow, original, BPF_NOEXIST);
            bpf_map_delete_elem(&pending_connect_map, &cookie);
        }
    } else if (ctx->args[1] == TCP_CLOSE) {
        bpf_map_delete_elem(&conn_meta_map, &flow);
        bpf_map_delete_elem(&pending_connect_map, &cookie);
    }
    return 1;
}

char LICENSE[] SEC("license") = "GPL";
