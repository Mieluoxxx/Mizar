# 子代理权限与工作区

`/agents 了解目录结构` 默认创建只读子代理。每个子代理有独立历史，完成后将报告送回所属父会话。打开 `/agents` 选中子代理看模式，按 Enter 查看目录、写入范围与操作记录，按 M 追问。对子代理的追问会沿用原权限和工作区。

## 分配编辑任务

```text
/agents --mode=edit --write-scope=src --write-scope=docs 更新解析器及文档
/agents --mode=edit --workspace=worktree 在独立工作树中修改 README
/agents --mode=edit --workspace=layerfs 在独立分支中更新索引
```

参数放在任务前面。用 `--` 结束参数。带空格的路径可用 Bridge 的 `writeScope` 数组传入。模型的 `subagent` 工具使用 `action: "spawn"` 和 `prompt`，Bridge 的 `subagent.spawn` 使用 `sessionId` 和 `task`。

```json
{
  "sessionId": "parent-id",
  "task": "更新解析器及文档",
  "mode": "edit",
  "workspace": "shared",
  "writeScope": ["src", "docs"]
}
```

- `read_only` 可使用父会话允许的内置文件查询工具。
- `edit` 额外允许父会话已有的内置 `write` 和 `edit`，同名宿主工具不获得这项权限。已有文件需先成功读取，读取报错或取消不会更新文件版本。写入在文件队列中检查版本和目录范围，遇到变更后重新读取。新建文件可直接写入。省略范围时可在整个工作区内编辑，禁止写入链接及 `.git`、`.mizar`。范围按相对文件名和目录匹配，不支持通配符。
- `inherit` 仅在全局配置显式允许时可用。它允许委派父会话已开放的 Shell 和外部工具，不能附带 `writeScope`。这些工具可产生工作区以外的副作用。工作树和宿主机挂载都不提供系统安全沙箱。

三种模式都禁止递归创建代理、安排定时任务和手动 handoff。Codemode 的嵌套操作服从相同授权，禁用输出落盘。修改父会话的工具权限后，已撤销的工具不能继续调用。TUI 的 Ask 审批交给当前前台父会话。父会话不在前台时拒绝需审批的操作。Bridge 没有交互式审批通道，配置 Ask 时仅允许只读代理。

## 全局配置

以下为全局 `settings.json` 示例。项目目录下的设置不能提升委派权限。修改后重新启动 Bridge，TUI 可用 `/reload`，更改授权设置会关闭原有子会话的运行槽并停止所属后台任务。再次追问时按当前授权上限复核。旧会话没有授权记录时按只读共享目录处理。

```json
{
  "subagent": {
    "defaultMode": "read_only",
    "maxMode": "edit",
    "maxActive": 128,
    "maxWriters": 8,
    "workspace": "shared",
    "layerfsSource": "/home/me/project",
    "layerfsProject": "shop/web"
  }
}
```

默认无需配置最后两项。每个父会话最多运行 128 个子代理。`edit` 和 `inherit` 同时计入写入名额。空闲或已完成的子代理不占名额。后台任务在当前回合可接收通知时直接投递。空闲子代理的完成通知静默排队，父会话追问并通过并发检查后才能继续运行。只允许调查时，将 `maxMode` 设为 `read_only`。对相同文件进行并发编辑前，请分配不同的写入范围。

## 隔离、恢复与清理

使用 `--isolated` 时只允许 `shared`，避免在个人目录留下持久化工作区。正常模式下，创建与恢复工作区在后台执行。每条 Git 或 LayerFS 命令最长等待 60 秒。若超时，先检查原工作树或挂载状态再重试。

- **shared** 直接使用父目录，写入会立即影响原文件。停止任务不会撤销已经落盘的修改。
- **worktree** 要求父目录是 Git 仓库根目录。从 HEAD 创建分离工作树，不包含主目录未提交的修改。子代理使用 `$MIZAR_HOME/workspaces/<子会话 ID>`，默认位于 `~/.mizar/workspaces`。可通过 `git worktree list` 查找，使用 `git -C <路径> status` 和 `git -C <路径> diff` 查看变更。确认已保留所需内容且不再追问后，使用 `git worktree remove <路径>` 清理。工作树丢失后拒绝恢复。
- **layerfs** 只使用用户自行提供的 [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs) 2.x 命令。Mizar 不捆绑、不安装、不下载 CLI 或 daemon。使用已配置的 LayerFS home、Store 和项目，保留用户设置的 `LAYERFS_CALLER`，缺省为 `mizar`。请先在同一环境验证 `layerfs branch get shop/web main` 和宿主挂载权限。配置的 `layerfsSource` 必须与父工作区实际路径一致，它只用于验证绑定。起始内容来自 `layerfsProject` 的 main 分支，不自动导入或上传本地目录。每个子会话派生同名分支并通过 `workspace mount --host` 挂载。回合结束时提交检查点，在正常退出或卸载时再次保存并解除挂载，追问时重新打开原分支。若提交失败，保留挂载供人工恢复。使用 `layerfs workspace list --detail` 和 `layerfs branch get shop/web <子会话 ID>` 查看。整合和删除持久分支由用户决定。

隔离失败时直接报告错误，不切回共享目录。Mizar 不自动合并隔离空间的改动。`subagent.list` 的 `changedFiles` 只记录本进程观察到的内置文件工具写入，包含 Codemode 嵌套调用。Shell、外部工具和进程外修改请使用对应工作区的差异命令核实。
