# 测试分层与复跑

## 原则

默认测试覆盖外部可见行为，以及会改变最终执行结果的关键契约；不依赖生产日志文案，不增加生产代码测试接口。可移植回归使用本地伪模型并自动清理临时资源。真实模型、特权文件系统、Firecracker 与 NLE 属于显式环境测试。

## 统一入口

- `make test-fast`：Python 策略匹配、Node 纯行为单测与三项 replay 校验。
- `make test`：构建当前二进制、Rust 单元/集成测试、`test-fast` 与可移植边界 E2E。
- `make test-nle`：需预先准备 `../.venv-nle` 的 NLE 初始化、文件系统、恢复与预测 E2E。
- `make test-priv`：显式运行 `scripts/priv-check.sh`。
- `make test-firecracker`：显式运行被忽略的 Firecracker MicroVM E2E。

所有测试使用本地替身或手工构造事件，不调用真实大模型。Node 回归在临时目录运行并由测试清理；失败时检查 Node 测试输出中的外部行为断言。可复跑全部便携检查：`make test-fast && make test`。
