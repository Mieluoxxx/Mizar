# 在 Mac mini 上构建 Mizar

从 `v0.3.5` 开始，macOS 只发布 Apple Silicon 安装包。Linux 保留 x86_64 和 ARM64。已有版本的附件保持原样。

## 手动构建

工作站配置了 SSH 别名 `mini` 后，在仓库根目录运行下列命令。它们只构建和取回文件，不修改 GitHub Release。

```sh
scripts/mini/collect.sh v0.5.1
cd target/mini
shasum -a 256 -c mizar-v0.5.1-aarch64-apple-darwin.tar.gz.sha256
```

也可以直接运行 `ssh mini '~/Builds/mizar/bin/build-macos.sh v0.5.1'`。安装包和校验文件位于 Mini 的 `~/Builds/mizar/dist/`。

## GitHub Actions 发版

当仓库变量 `MIZAR_MACOS_BUILDER` 为 `mini` 且仓库所有者向 `Mieluoxxx/Mizar` 推送版本标签时，Release 工作流创建带运行编号的草稿。Mini 的用户级 LaunchAgent 每 90 秒检查一次。它只接受 GitHub Actions 创建的草稿，并核对原仓库、工作流、事件、操作者、标签、运行状态和提交。提交必须在远端 `main` 的历史中，清单版本必须匹配标签。普通 PR 不执行 Mini 构建。

Mini 向对应的草稿上传 ARM64 安装包。GitHub 的 Ubuntu 作业等候最多 30 分钟，下载并核对附件摘要，再与两个 Linux 包、SDK、安装器和校验文件一起发布。工作流结束后，Mini 不再响应该运行编号。Mini 没有注册为通用 Actions Runner。

如果 Mini 离线或等待超时，先确认原工作流已经结束，用同一个标签重新派发工作流。将 `TAG` 设为原版本标签后运行 `gh workflow run release.yml --ref "$TAG" -f tag="$TAG"`。工作流引用和输入必须指向同一标签，构建和发布检出的提交必须与工作流 SHA 一致，以保证 npm 来源证明准确。手动运行使用 GitHub 托管的 macOS。将仓库变量改为 `github` 后，后续推送标签也会改用托管构建。不要对已发布的旧版本重新运行发布流程。

## 部署和维护

构建机需要 Apple Silicon、Xcode Command Line Tools、`~/.cargo/bin/rustup`、`/usr/bin/python3` 及 `/opt/homebrew/bin/gh`。后台任务使用 Mini 上已登录的 GitHub CLI，须有读取 Actions、读写 Release 的权限。构建脚本本身只需公开的 Git 仓库和 Rust 工具链。

首次部署时在工作站执行以下命令。工具链升级时，按 `rust-toolchain.toml` 更新版本号。

```sh
ssh mini 'umask 077; mkdir -p ~/Builds/mizar/bin ~/Builds/mizar/logs'
ssh mini 'rustup toolchain install 1.98.0 --profile minimal --target aarch64-apple-darwin --component rustfmt,clippy --no-self-update'
scp scripts/mini/{build-macos.sh,build.sb,watch.py,install-agent.sh} mini:Builds/mizar/bin/
ssh mini 'bash ~/Builds/mizar/bin/install-agent.sh'
gh variable set MIZAR_MACOS_BUILDER --repo Mieluoxxx/Mizar --body mini
```

`~/Builds/mizar/source` 是专用检出目录，不要在内开发。构建使用 6 个并发作业、独立的 `deps` 和 `work/target` 缓存。文件锁限制同时只能有一次构建。启动时可用磁盘低于 25 GiB 会拒绝构建。更新依赖时按锁文件联网获取缺失的包，编译和运行版本检查时清空继承环境并通过 `sandbox-exec` 限制网络和文件访问。这是进程级限制，仍须信任合入主分支的代码。脚本更新后需重新复制到 Mini，服务不会自动执行标签中的新版管理脚本。

从工作站检查服务与日志。

```sh
ssh mini 'launchctl print user/$(id -u)/com.mizar.release-arm64'
ssh mini 'cd ~/Builds/mizar && cat logs/last-check && tail logs/agent.err'
ssh mini 'cd ~/Builds/mizar && du -sh deps work/target dist && df -h .'
```

服务按周期退出，空闲时显示 `not running` 属正常情况。检查 `last exit code` 和 `logs/last-check` 是否更新。每个标签的构建记录保存在 `logs/<tag>.log`。重启后需确保用户后台域可用，GitHub CLI 仍可读取仓库。需要暂停服务时，先确认没有构建运行，再执行 `ssh mini 'launchctl bootout user/$(id -u)/com.mizar.release-arm64'`。恢复时执行 `ssh mini 'launchctl bootstrap user/$(id -u) ~/Library/LaunchAgents/com.mizar.release-arm64.plist'`。
