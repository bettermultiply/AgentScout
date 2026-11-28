# 已结束会话的续聊

`ascout runs` 列出运行目录中的 id。`ascout --resume <run-id>` 获取对应运行的锁，从 `events.jsonl` 找到最近成功结束的 task 和权威 Pi 会话引用。Pi 通过公开的 `SessionManager.open` 打开原生文件并先交付历史，然后开放输入。旧运行可以使用 `session.jsonl` 指向的会话文件，旧 `session-*` 目录名仍可用。引用缺失或不可读时启动失败。同一个 run 同时只允许一个 control plane 打开。

control plane 启动空 Tree，Runtime 取当前工作区内容建立新的根环境。默认使用运行记录中的工作区路径，`--cwd` 可以指定路径。打开会话后等待用户输入，下一条 prompt 产生新 task 并照常经过投机准入。任务完成、正常退出和会话打开都通过既有进程与通信边界协调。

续聊默认使用运行目录中 `policy.json` 的策略名和参数，并从当前策略目录加载策略源码。显式 `--policy <name>` 使用指定策略的当前配置。[Policy 记录格式](policy-engine.md#运行策略记录)

`node --test tests/resume-ended.mjs` 使用真实 Pi、NLE 与文件系统 Runtime，以及本地伪模型，覆盖继承历史与输入就绪的顺序、并发打开、缺失引用、当前工作区内容、策略参数沿用和覆盖、续聊后的投机及运行列表。
