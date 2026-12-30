# AI Worker

[English](README.md) · 简体中文

AI Worker 是一个后台任务执行程序。它通过 Nexus Host 接收任务，调用模型和这台电脑上的工具，再把进度和结果交回 Host。用户在老六或其他 Nexus 客户端里派任务、回答追问和查看结果。

已有可接单的 AI 会话时，可以不装 Worker。需要一个不依赖第三方命令行客户端的执行端时，可以启用内置引擎。Worker 没有聊天窗口，命令行用于启动和管理。

## 启动

构建需要 Rust 和 Cargo，以及编译原生依赖的 C/C++ 工具链和 CMake。构建和默认测试都可以在这个仓库单独完成。接单时需要一个运行中的兼容 Nexus Host 和一个能调用工具的模型。

```sh
cargo build --locked --release --bin nexus-worker
./target/release/nexus-worker version
```

已有 Nexus 任务模型设置时，Worker 默认读取系统配置目录下的 `nexus/config.json`。要单独配置，请在仓库外创建一个文件，用 `NEXUS_CONFIG` 指向它。例如，本机运行着兼容 OpenAI Chat Completions 的模型服务时，把下方的地址和模型名换成服务实际提供的值。

```json
{
  "worker_claude": false,
  "order": ["local"],
  "providers": {
    "local": {
      "name": "本机模型",
      "base_url": "http://localhost:11434/v1",
      "model": "your-model"
    }
  }
}
```

以下命令假设配置已保存在用户目录下，Host 正在本机默认端口运行。

```sh
export NEXUS_CONFIG="$HOME/.config/ai-worker/config.json"
./target/release/nexus-worker --host 127.0.0.1:5799 --root "$HOME/.local/state/ai-worker"
```

- `--root` 存放连接、任务和升级状态。不同实例应使用独立的状态目录。请勿在同一个 Host 上重复启动同一身份的 Worker。
- 在客户端的在线会话里找 **AI Worker**。为兼容现有派单规则，协议标识仍为 `mr-six:worker`。先试着让它报告当前工作目录，检查结果是否回到发起会话。
- 内置引擎可使用本机或云端模型。本机 HTTP 回环地址可不填密钥。云端服务需要有效凭据，使用前请在仓库外配置。每个新任务都会重读设置。
- Worker 能操作本机文件和运行命令，请只连接可信的 Host，并用有相应权限的普通账户启动。卸载时用 `--leave` 通知 Host 注销该身份。

执行任务时，可以在当前派单的报告里看到最近一个工具步骤。每次运行从第 1 步开始计数。进度只显示预设的操作类别，不含命令参数或模型原文。断线恢复后只上报最新状态。遇到追问时等待你回答，任务结束后显示最终结果。

## 测试

```sh
cargo test --locked --workspace
NEXUS_TEST_HOST=/absolute/path/to/n2n-nexus-host cargo test --locked --workspace --features host-tests
```

第二条命令用指定的 Host 可执行文件启动临时实例，使用独立目录和随机端口。测试覆盖双向消息、重连、派单、工具调用、取消、重启恢复和结果回传。模型接口由测试程序模拟，不需要真实账号。

## 单独打包和升级

`packaging/component.sh worker-linux-x64 <版本号>` 只构建 Worker。其他目标为 `worker-linux-arm64`、`worker-windows-x64` 和 `worker-macos-arm64`。Linux 使用对应架构的机器，Windows 在 WSL 里用 cargo-xwin，macOS 在 Apple 芯片的 Mac 上构建。产物位于 Cargo 目标目录的 `installer/` 中。

构建时设置 `NEXUS_UPDATE_URL` 才能从签名清单检查更新。`nexus-worker auto-update status --root <状态目录>` 查看状态，`check` 检查版本，`run` 执行升级，`on` 和 `off` 控制自动升级。管理命令使用与启动时相同的状态目录。

## 代码边界

源自 Nexus Next 提交 `d852fc91a9b8`。`worker/` 包含运行程序、工具和升级逻辑，`module/` 与 `modules/` 承载后台模块，`shared/` 提供所需的 Rust 库。`contract/hook.json` 和 `contract/release.json` 是连接与升级协议快照，更新时需与目标 Host 联测。

## 许可证

[Apache License 2.0](LICENSE)
