# DBX-Next 项目维护规则

本文件是 `D:\_code\开源项目\dbx` 的项目级执行规则。它描述社区仓库如何跟踪 `t8y2/dbx`，如何保留 DBX-Next 自有功能，以及如何准备提交给官方仓库的线性 PR。

## 仓库和分支职责

- `main` 是 DBX-Next 社区发布主线。所有社区功能和上游同步都必须保留为单父提交。
- `upstream-main` 是官方 `t8y2/dbx` 的原始 `main` 镜像。它只允许快进，不在这个分支修改源码。
- `sync/upstream-<短 SHA>` 是一次上游集成的临时分支。它只处理一个固定的官方 SHA，完成后删除。
- `upstream/<功能名>` 是提交给官方仓库的功能分支。它必须从最新 `upstream-main` 创建，并且整个新增区间不能含 merge commit。

不要在本地创建定时 Codex 任务。GitHub Actions 负责检查官方更新，本机会话只在用户说“同步上游”“检查并处理更新”或“处理冲突”时执行人工接手。

## 标准上游同步流程

1. 确认工作树干净，读取 `git status --short --branch`、当前 `main`、`upstream-main` 和 `.github/scripts/dbx-next-upstream-base`。
2. 获取官方引用。

   ```powershell
   git fetch --prune upstream '+refs/heads/main:refs/remotes/upstream/main'
   git fetch --prune next '+refs/heads/*:refs/remotes/next/*'
   ```

3. 固定本批次的官方目标 SHA。默认使用 `refs/remotes/upstream/main` 的完整 SHA。有人正在处理冲突时，后续官方提交进入下一批。
4. 用同步规划器预演。

   ```powershell
   node scripts/next-upstream-sync.mjs --target <官方完整 SHA> --report tmp/dbx-next-sync-plan.json
   ```

5. 返回 `current` 时结束本批次。返回 `ready` 时先运行前端和 CLI/MCP 检查，再用规划器生成的单父候选提交。
6. 返回 `blocked` 时创建或继续对应的 `sync/upstream-<短 SHA>` 工作树，并在干净工作树执行以下命令。

   ```powershell
   node scripts/next-upstream-sync.mjs --target <官方完整 SHA> --stage
   ```

   冲突文件保留三方索引。普通官方功能优先合入。社区拥有文件保留 DBX-Next 的安全边界和用户可见行为，再补入与社区功能无关的官方改动。

7. 解决冲突后运行格式、类型、定向回归、CLI/MCP 测试和必要的前端检查。确认 `git diff --check` 的新增问题只来自已核实的官方文件。
8. 更新 `.github/scripts/dbx-next-upstream-base` 到本批次官方 SHA。
9. 生成单父同步提交。提交正文必须包含 `Upstream-Repository`、`Upstream-Base` 和 `Upstream-Commit`。
10. 使用 `git rev-list --parents -n 1 <同步提交>` 验证只有一个父提交，再把同步分支快进到 `main`。
11. 运行同步规划器再次确认返回 `current`，然后核对工作树、`main` 和远端 `main` 的完整 SHA。

此前已处理的冲突可以由 Git 的 `rerere` 辅助回放。回放结果必须逐文件复查，并以合并后的测试结果为准。历史上一次解决结果不能替代本批次的代码审查。

## 社区拥有的冲突接缝

下面的区域承载 DBX-Next 的长期功能。上游同步发生冲突时，先保留这些行为，再吸收不影响其边界的官方改动。

- CLI 和 MCP 的安全策略、连接管理、连接包导入、批量 SQL、插件工具调用以及 NATS 只读兼容。
- 插件自动化声明、`automation/tools` 和 `automation/call`、旧 `mcp/tools` 和 `mcp/call` 兼容、连接创建串行化和进程清理。
- DBX-Next 的更新源、签名更新清单、CNB/GitHub 版本跳转、便携数据目录和密钥错误缓存。
- 连接选择器的社区分类、连接删除收尾、查询结果边界和迁移密钥重试。
- `skills/dbx` 及其嵌入 CLI 的文档。Skill 版本与 `crates/dbx-cli/src/agent_skill.rs` 里的 `SKILL_VERSION` 必须保持一致。

同一个文件连续两批都产生冲突时，应把社区逻辑移到社区模块或独立适配层，并减少宿主共享文件中的修改范围。不能为了得到干净合并而删除安全检查、只读边界、连接范围检查、生产库保护或更新签名校验。

## GitHub Actions 的职责

`.github/workflows/sync-upstream-next.yml` 每 6 小时刷新 `upstream-main`，执行固定 SHA 的同步预演，并在干净候选通过验证后生成单父提交。冲突或验证失败时，工作流保留报告和冲突清单，等待维护者处理。不得把失败批次强行推进 `main`。

上游镜像推送需要工作流权限或仓库部署密钥。使用部署密钥前，必须验证旧 SHA、目标 SHA、仓库和开放 PR 状态，并运行 `.github/scripts/dbx-next-check-mirror.py`。镜像只推送官方提交，不执行官方工作流。

`release-next.yml` 监听 `main` 推送、版本标签和手动 dispatch。`main` 推送会读取 `package.json` 版本，在对应 `v<version>` 尚未发布时自动构建 CLI、桌面包、便携包、更新清单和签名并创建 Release。相同版本已经发布时安全跳过，发布新代码前先同步提升 `package.json` 与 Tauri 版本。标签和手动 dispatch 继续支持显式发布。发布前后都要核对源码 SHA、Release 目标 SHA、`latest.json`、签名文件和 `SHA256SUMS`。发布检查失败时保留失败记录，不跳过验证直接发包。

## 向官方提交 PR

1. 更新 `upstream-main` 后，从它创建 `upstream/<功能名>`。
2. 只放一个功能主题。提交按可审查的原子步骤组织，每个提交只有一个父提交。
3. 不在功能分支合并 `main`、`upstream-main` 或其他功能分支。需要追上官方时使用明确的 rebase，并复查每个重放提交。
4. 提交前运行官方仓库要求的格式、单测和构建检查。涉及 CLI、MCP 或插件时，附带协议兼容性和只读/写入边界测试。
5. 推送后创建普通 PR，保留线性提交。不要使用 squash merge 代替本地整理，也不要用 force push 改写已经供审查的提交，除非用户明确要求。
6. PR 被官方拒绝时，保留 DBX-Next 社区实现和同步历史。把官方反馈转为新的社区提交或新的官方 PR，不删除社区功能。

## 提交和清理要求

- 提交前运行 `git status --short --branch`、`git diff --cached --check` 和定向测试。
- 临时报告、抓包、构建产物和交接文件放在已忽略的 `tmp/` 下。正式文档才进入 `docs/`。
- 不提交密钥、令牌、数据库副本、更新私钥、临时日志或本机路径凭据。
- 交付后只删除已合入主线、没有独有内容且没有活动 PR 的临时分支和工作树。保留仍有独有改动的工作树，并把路径写入交接记录。
