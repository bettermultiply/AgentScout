# Executed inside the read-only, isolated worker before importing any policy code.
import ctypes as _ct
import errno as _errno


def _restrict():
    sec = _ct.CDLL('libseccomp.so.2')
    sec.seccomp_init.argtypes = [_ct.c_uint32]
    sec.seccomp_init.restype = _ct.c_void_p
    sec.seccomp_syscall_resolve_name.argtypes = [_ct.c_char_p]
    sec.seccomp_rule_add_array.argtypes = [_ct.c_void_p, _ct.c_uint32, _ct.c_int, _ct.c_uint, _ct.c_void_p]
    sec.seccomp_load.argtypes = [_ct.c_void_p]
    sec.seccomp_release.argtypes = [_ct.c_void_p]

    class Arg(_ct.Structure):
        _fields_ = [('arg', _ct.c_uint), ('op', _ct.c_int), ('mask', _ct.c_uint64), ('value', _ct.c_uint64)]

    ctx = sec.seccomp_init(0x7fff0000)  # SCMP_ACT_ALLOW
    if not ctx:
        raise RuntimeError('Cannot initialize offline policy syscall filter')
    try:
        def deny(name, error=_errno.EPERM, arg=None):
            syscall = sec.seccomp_syscall_resolve_name(name)
            if syscall >= 0 and sec.seccomp_rule_add_array(ctx, 0x00050000 | error, syscall,
                    int(arg is not None), _ct.byref(arg) if arg is not None else None) != 0:
                raise RuntimeError('Cannot add offline policy syscall filter')

        for name in (b'execve', b'execveat', b'fork', b'vfork', b'socket', b'socketpair', b'connect',
                     b'bind', b'listen', b'accept', b'accept4', b'ptrace', b'process_vm_writev',
                     b'io_uring_setup', b'unshare', b'setns', b'mount', b'fsopen', b'bpf'):
            deny(name)
        # Existing runner threads are allowed; subprocesses and new namespaces are not.
        deny(b'clone3', _errno.ENOSYS)
        deny(b'clone', arg=Arg(0, 7, 0x10000, 0))  # SCMP_CMP_MASKED_EQ, CLONE_THREAD
        if sec.seccomp_load(ctx) != 0:
            raise RuntimeError('Cannot load offline policy syscall filter')
    finally:
        sec.seccomp_release(ctx)


_restrict()
