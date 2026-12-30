# AI Worker

English · [简体中文](README_zh.md)

AI Worker runs tasks on your computer in the background. Send a task from Mr Six or another Nexus client. Nexus Host delivers it to AI Worker, which calls a model, uses local tools, and sends progress and results back to the client. You can answer follow-up questions in the same conversation.

If you already have an AI session that accepts tasks, you can skip AI Worker. Its built-in engine gives you a way to run tasks without a third-party AI command-line client. AI Worker has no chat window. Use its command line to start it and manage updates.

## Get started

You need Rust, Cargo, a C/C++ toolchain, and CMake to build AI Worker. You can build it and run the default tests from this repository alone. To run tasks, you also need a compatible Nexus Host and a model that supports tool calls.

### 1. Build the worker

```sh
cargo build --locked --release --bin nexus-worker
./target/release/nexus-worker version
```

### 2. Choose a model

AI Worker reads `nexus/config.json` in your system configuration directory by default. If you already configured a task model there, you can skip this step.

To use a separate configuration, create a file outside the repository and point `NEXUS_CONFIG` to it. For a local server that supports the OpenAI Chat Completions API, save this example as `$HOME/.config/ai-worker/config.json`. Replace the base URL and model name with those of your server.

```json
{
  "worker_claude": false,
  "order": ["local"],
  "providers": {
    "local": {
      "name": "Local model",
      "base_url": "http://localhost:11434/v1",
      "model": "your-model"
    }
  }
}
```

```sh
export NEXUS_CONFIG="$HOME/.config/ai-worker/config.json"
```

A model served over HTTP on a loopback address can run without an API key. For a cloud model, configure credentials outside the repository. AI Worker reads the settings again at the start of each task.

### 3. Connect to Nexus Host

AI Worker can read and write files and run commands on your computer. Connect only to a trusted Host and run the worker as a regular user with the permissions needed for the task.

With Nexus Host listening on its default local port, run the following command.

```sh
./target/release/nexus-worker --host 127.0.0.1:5799 --root "$HOME/.local/state/ai-worker"
```

The `--root` directory holds connection, task, and update state. Give each instance a separate directory and avoid running two workers with the same identity on one Host.

### 4. Send a task

Find **AI Worker** in your client's online sessions. Ask it to report its current working directory and check that the answer returns to the same conversation. For compatibility with existing routing rules, its protocol ID is `mr-six:worker`.

While a task runs, the latest tool step appears in the current dispatch report. The step number restarts with each run. Progress uses fixed descriptions and omits command arguments and model text. After a disconnect, only the latest state is sent. A question waits for your answer, and a result replaces progress.

When uninstalling AI Worker, use `--leave` to unregister it from the Host.

## Tests

```sh
cargo test --locked --workspace
NEXUS_TEST_HOST=/absolute/path/to/n2n-nexus-host cargo test --locked --workspace --features host-tests
```

The second command starts temporary Host instances with separate data directories and dynamically assigned ports. The tests cover two-way messaging, reconnection, task dispatch, tool calls, cancellation, recovery after a restart, and result delivery. They use a mock model service and require no model account.

## Packaging and updates

Run `packaging/component.sh worker-linux-x64 <version>` to build only AI Worker. The other targets are `worker-linux-arm64`, `worker-windows-x64`, and `worker-macos-arm64`. Build Linux packages on a machine with the matching architecture, Windows packages in WSL with cargo-xwin, and macOS packages on Apple silicon. The script writes the executable to `installer/` under Cargo's target directory.

Set `NEXUS_UPDATE_URL` at build time to enable updates from a signed manifest. Use the same state directory you passed at startup. Run `nexus-worker auto-update status --root <directory>` to show the current settings. Replace `status` with `check` to look for updates, `run` to install an update, or `on` and `off` to control automatic updates.

## Repository layout

AI Worker was extracted from Nexus Next at commit `d852fc91a9b8`.

- [worker/](worker/) contains the executable, tools, and updater.
- [module/](module/) and [modules/](modules/) contain the module framework and background modules.
- [shared/](shared/) contains the Rust libraries used by the worker.
- [contract/hook.json](contract/hook.json) and [contract/release.json](contract/release.json) are snapshots of the connection and update protocols. Run the integration tests against the target Host when updating them.

## License

[Apache License 2.0](LICENSE)
