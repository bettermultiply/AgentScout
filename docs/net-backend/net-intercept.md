# 执行期网络拦截与观测

## 配置和能力

在 Runtime Adapter 的 `backends` 中登记一个 `type: "network"` 的实例。`config.resolvers` 是信任的 resolver IP 数组，缺省为空。执行路由使用提供 holder `exec` 的 `filesystem` 实例。`network` 配置用于向同一 Runtime 的文件系统执行器安装网络拦截。

```json
{
  "control_address": "127.0.0.1:12345",
  "adapter_instance": "local",
  "backends": [
    {"id":"fs", "type":"filesystem", "config":{"state_directory":"/var/lib/ascout"}},
    {"id":"net", "type":"network", "config":{"resolvers":["127.0.0.53"]}}
  ],
  "policy": {"default":["fs"]}
}
```

运行端需要可委派的 cgroup v2、bpffs、可附加 BPF 钩子的权限、双栈回环、系统根证书包和 `/usr/bin/openssl`。Runtime 仅在相关钩子和代理初始化成功、所有可达 `exec` 路由都经过受管 holder 时声明 `net_intercept`。缺少能力时沿用 Policy 执行前门控。`eec` 还要求存在实际登记的模拟器，内置配置缺省为空。

`ProcessCgroupManager` 管理实例锁、崩溃恢复和每环境的 `holder/`、`cmds/`、`bg/`。PID 加入命令 cgroup 后，所有已启用的拦截器完成登记才放行执行。环境退出时关闭该环境的代理连接。正常退出后留存的连接随进程转给同一环境的 `bg/`，后续流量适用环境规则。

## 传输与策略

| 流量 | 全 `allow` | 含受限条件 | 全 `deny` |
|---|---|---|---|
| 受管 TCP | 进代理观测 | 进代理裁决 | 进代理写 `policy_deny` 并终止命令 |
| 配置 resolver IP 的 UDP 53 | 放行 | 端点级放行 | 拒绝并标记命令 |
| 其他 UDP | 放行 | 传输级拒绝，包括 QUIC | 拒绝并标记命令 |

TCP 使用独立 IPv4 和 IPv6 监听器。代理按已建立连接的规范化四元组原子取出原始目标和 cgroup ID，元数据丢失或归属不明时直接关闭连接。非全 `deny` 时对受信 resolver 的 UDP 53 放行只匹配端点，允许的载荷由 resolver 自行解释。批准前零外发的范围是受管业务请求。UDP 传输拒绝用于促使 QUIC 客户端回退到 TCP，全 `deny` 的 UDP 拒绝才转为动作拒绝终态。

## HTTP 与 TLS

- 明文 HTTP/1.1（含长连接）和明文 HTTP/2（连接前言，不经 Upgrade）逐请求裁决。HTTP/1.1 使用 `Host`，HTTP/2 使用 `:authority`；域名规范化后匹配，方法按 HTTP 规定区分大小写。无法判定时取 `net_access` 规则集的最严上界，不转发无法验证的 HTTP 请求。
- TLS 的 SNI 透传按握手声明的域名对整条连接裁决，不检查加密载荷中的 HTTP 请求。有方法条件或 SNI 命中可模拟注册项时启用 MITM。环境退出或规则变化时关闭旧连接，新的连接使用新规则。
- MITM 的客户端侧和上游 TLS 都支持 ALPN `h2` 与 `http/1.1`。MITM 逐 HTTP/1.1 请求或 HTTP/2 stream 校验规范化的请求域名与 SNI 一致；如果 HTTP/2 同时携带 `Host`，它必须与 `:authority` 一致。上游 TLS 验证系统信任链和域名。拦截 HTTP/1.1 时关闭连接，拦截 HTTP/2 时重置对应 stream；被拦截或模拟的请求不连接上游。当前拒绝 `CONNECT`、协议升级、HTTP/1.1 请求分块编码、请求 trailer 和 `Expect`。
- `BaseRuntime` 保持同步。网络代理在独立的 Tokio 运行时中使用 Hyper、tokio-rustls 和 ring，连接不再各占一个线程。上游按请求建立连接，不复用。固定参数调用 `/usr/bin/openssl`，签发的域名叶子证书在内存中按最近使用顺序缓存，最多 64 项。CA 私钥权限为 `0600`，存于受管环境挂载遮盖的状态目录。holder 只读挂载合并公钥包，并以 `SSL_CERT_FILE`、`REQUESTS_CA_BUNDLE`、`NODE_EXTRA_CA_CERTS`、`CURL_CA_BUNDLE` 指向该包。
- 并发代理连接上限为 128，每条 HTTP/2 连接最多 16 个并发 stream，整个代理最多同时接收和处理 32 个请求。TLS ClientHello 上限为 64 KiB，HTTP 请求头上限为 32 KiB，请求体上限为 8 MiB。握手和请求处理有期限。
- 进程实例恢复只读取统一的锁记录格式：第一行是 cgroup 父路径（可空），第二行是可选的 `pins` 标记。不再按旧的单行格式恢复。

## 模拟与终态

`SimulatableRegistry` 可枚举已登记的规范化域名模式、HTTP 方法和路径前缀，并拒绝重叠键。`NetSimulator` 接收经过裁决的请求，返回带 `X-AScout-Source: simulator` 的本地响应，观测标为 `simulated: true`。`simulate` 缺失匹配或模拟失败时按 `block` 处理。

触发网络 `block` 或 `deny` 时，代理关闭连接，Runtime 记录内存终态并终止命令。`effect_net_blocked` 或 `policy_deny` 提供规则 epoch 和已知目标，`action_net_accesses` 提供去重访问明细及 `truncated`。控制面可通过 Policy 的 `action_net_accesses` 指标读取动作记录。`effect` 自定义函数收到 `effect_descriptor.kind: action_effect_held` 时，描述符附动作、运行代次、终态以及网络和文件观测。返回 `{"decision":"discard"}` 丢弃，返回 `{"decision":"deliver"}` 交付原结果，可附 `override_output` 替换结果。未配置自定义裁决或裁决失败时，控制面发出 `discard`。Instrumentation 仅在 `(branch_id, action_id, generation)` 收到明确裁决后处理缓冲。晋升本身不会释放网络动作结果。

## 验证

本地模拟测试 `simulated_tls_request_uses_local_certificate_and_never_connects_upstream` 使用 Rust mock 通过真实 loopback TLS 校验端到端模拟。特权测试 `priv_net_intercept_redirects_both_families_and_enforces_udp` 需要在可挂载 BPF 的 cgroup v2 环境运行。
