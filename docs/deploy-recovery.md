# 冷部署迁移与恢复

热部署不执行数据库迁移。本页针对冷部署（包括 `-Managed`）。任何失败都**不要**把旧快照覆盖到当前数据目录：在线备份之后仍可能有已提交写入。

## 部署前

发布目录依次取 `-ReleaseRoot`、`HARNESS_RELEASE_ROOT`、`<HarnessHome>/releases`。快照根取 `HARNESS_DEPLOY_BACKUP_ROOT` 或 `<HarnessHome>/backups`；卷不可用或创建失败时会警告并尝试退回实例主目录。先用 `-DryRun` 核对计划，实际恢复以部署日志标出的目录为准。保留策略也检查实例主目录里的旧快照。

冷部署的忙碌检查和 keeper 热切的交接检查是两道不同的检查。遇到阻塞先按提示核对会话、作业和进程归属，等待完成或明确取消。`-Force` 不能让不可交接的运行状态变得可迁移。

- 预留工作空间和备份空间，使用仅运行账号可读的加密卷或受限目录。部署快照现在**只含** `database.sqlite` 的 SQLite 在线快照（目录 `backup-pre-*/pre-stop/data/database.sqlite`，经 quick_check 校验），且仅当目标版本带有线上库尚未执行的迁移（或无法判断）时才创建；无新迁移或指定 `-SkipBackup` 时不创建备份目录。附件/blob、配置和认证文件不再备份，需另行保护。空间预检按数据库文件（含 WAL）大小估算。默认只保留一份最新备份（`-Keep` / `HARNESS_DEPLOY_KEEP_BACKUPS`）。快照不能发到工单或 Git。备份根可用 `HARNESS_DEPLOY_BACKUP_ROOT` 指定。
- 启动前从独立快照读取数据库大小和迁移版本。0032 之前的库可能要重建 session 并做全库外键检查，默认冷启动健康等待从 90 秒提高到 600 秒。已知大库可显式指定 `-SmokeTimeoutSeconds 1200`（10–3600 秒），手工值优先；这只影响等待，不减少一致性检查，也不改变热切预算。除上线日常版本外，先拿隔离副本演练同版本升级，记录耗时和磁盘峰值。
- 需要 Claude 时额外传 `-RequireClaudeReady`。除常规冒烟外，读取 `provider.list` 等待最多约 40 秒，要求目录可用且启动自检通过。不会发对话、不会对其他供应商做额外检测。不报告此字段的旧版不要使用此开关。热切后冒烟失败**不**撤销已提交的热切。

## 出现 Manual recovery required

1. 暂停部署和写入，查看 `deploy-history.jsonl`、`deploy-state-<port>.json`、启动日志及 keeper 状态，核对实际监听者。若仍有写者或所有者不明确，先确认，不要强杀、重复启动或删除 WAL。记下失败目标、先前版本及错误中的 Backup 目录。
2. 保留原服务目录和带 `RECOVERY_REQUIRED` 的快照。实例已完全停止后，另做一份**当前**目录的受限完整副本（保留 DB、WAL、附件和配置）。不要把一次快照的 SQLite 文件与另一次的 WAL 混放。以下命令只检查备份和差异，不做恢复：

   ```powershell
   $backup = Read-Host 'Backup directory from the failure'
   $homeDir = Read-Host 'HarnessHome'
   $before = Join-Path $backup 'pre-stop/data/database.sqlite'
   node scripts/deploy-db-check.mjs $before
   node scripts/deploy-rollback-schema.mjs $before (Join-Path $homeDir 'data/database.sqlite')
   # 版本不同会返回非零。这不是将旧库复制回去的许可。
   $sid = Read-Host 'Known session id in the snapshot'
   harness backup verify --snapshot-db $before --session-id $sid
   ```

   会话校验仅覆盖指定会话，不能代替全库验证。验证器拒绝有活动 sidecar 的库；请用独立、完整、已做检查点的离线副本。
3. **优先前滚**：选择兼容当前迁移校验和且已修复启动问题的构建，在隔离副本验证后使用明确的提交重新冷部署。不要对不兼容的库强行 `-Rollback`、修改迁移表或删掉外键校验。没有兼容版本时保持停机，在隔离目录比较当前副本与迁移前快照，制定数据差异补录计划并确认可接受的数据损失，再手工切换；切勿用新启动直接执行旧队列来验证。
4. 确认监听 PID、`/healthz` 构建、最近会话和附件、未完成任务与账户配置均正确，最新写入已核对，才可在对应备份根手工移除 `RECOVERY_REQUIRED` **标记文件**。保留策略会在后续成功冷部署时清理超额快照。未解决的标记不受 `-Keep` 限制；每个备份根、每个端口还会保留最新成功跨迁移的 `PRE_MIGRATION` 快照。定期检查空间。

## 热部署超时

- 旧实例的围栏请求总预算 150 秒（内部预排空 120 秒及批次会合 20 秒）。超时时不发送 detach，确认 abort 后才复用原控制链路。
- GO 后确认慢时继续等同一份回复（30 秒 + 最多 30 秒宽限），不重复发 GO 或恢复指令。仅确认进程退出后才走原有故障恢复。进程仍在但控制回复不明时，会返回 `committed_unconfirmed`，保留实例、禁止复用该控制通道，不代表已安全切换或可重试。
- 记录 deploy_id，执行 `harness keeper status <endpoint>`，结合实际监听 PID、`/healthz` 的 backend_commit 和会话进度核对；先让现有工作结束，再进行受控冷启动。若监听者与 keeper 不一致，先核实归属，不强制替换。
- 热接管后只按原有冷启动规则恢复已持久化、仍有资格的空闲 Claude 缓存基线。活跃会话、仅绑定进程内适配器的 API 基线不会被推断或重建。
