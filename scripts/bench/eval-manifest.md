# Minar 离线评测指纹

适用于**每题一个隔离的 Minar 主会话，未启动子会话**。使用 Node 24，无需依赖安装、Harbor、模型、密钥或联网。不会启动评测，不会读取聊天正文；实际清单只读显式提供的 SQLite 快照，拟合差异用固定夹具验证。建议把 spec、清单、真实数据库和轨迹存放在私有目录，不提交公开仓库。

1. 跑评测**之前**，为每组选一个 spec，保存 plan：

   ```sh
   node scripts/bench/eval-manifest.mjs plan --spec baseline-spec.json \
     --task path/to/harbor-task --binary path/to/staged/bin/harness > baseline-plan.json
   ```
2. 评测结束后，从仍可读的隔离试验 SQLite 采集实际清单。填入这次执行实际使用的 spec、题目和二进制，不要用 plan 替代实际配置；不一致会写入 `evidence.issues`：

   ```sh
   node scripts/bench/eval-manifest.mjs actual --plan baseline-plan.json \
     --spec baseline-spec.json --task path/to/harbor-task --binary path/to/staged/bin/harness \
     --db path/to/isolated.sqlite --session ses_recorded > baseline-actual.json
   ```
3. 两组实际清单才可比较。只允许一个预先声明的变化：

   ```sh
   node scripts/bench/eval-manifest.mjs compare --base baseline-actual.json \
     --candidate candidate-actual.json --change feature:receipt_facts
   ```

   只比较构建版本时用 `--change stage`。不符合对照（包括目标变量没变）返回退出码 2，且不展示配对成本。读档或参数错误返回 1。

示例 spec，费率为**示例**；应换成实验统一的价格表、真实镜像摘要和构建版本：

```json
{
  "task_id": "tinyledger-v6s",
  "image_digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111",
  "backend": "claude-bridge",
  "provider": "claude-bridge",
  "model": "claude-sonnet-example",
  "effort": "high",
  "context_window": 256000,
  "cache_ttl_secs": 300,
  "cache_start": "cold",
  "auth": "apikey",
  "stage_commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "features": { "receipt_facts": false },
  "usd_per_million": {
    "input_uncached": 3,
    "cache_read": 0.3,
    "cache_write_5m": 3.75,
    "cache_write_1h": 6,
    "output_total": 15
  }
}
```

- **已读取证据：** 分别哈希 Harbor 的 `task.toml`、`instruction.md`、`environment/`（题目输入）与 `tests/`（判分脚本），另哈希指定二进制。仅普通文件和目录；整个测试包含哪些外部资产仍由使用者决定。SQLite 记录核对已结算的主会话路由、计量条目、重试事件与采集时的特性快照。不会尝试读取密钥、原始轨迹、prompt，输出不含本地路径和会话/请求 ID。
- **仍是声明：** 容器镜像、构建 commit、上下文窗口、TTL、冷/热缓存和认证类别来自 spec，不冒充从历史计量表逐请求观测。比较前保持试验隔离；从采集时的配置不能倒推整段会话没改过配置。未知、预估、部分计量或未分配的 cache-write TTL 不按 0 计成本。若缺数据，`normalized_usd_by_component` 为 `null`。
- **不代表：** 归一成本不是实际扣款；`usage_rows` 和 `retry_events` 不是完整的请求次数；此工具不启动模型、不运行判分，不用一个配对证明因果，不做跨 harness 或含子代理成本归因。

离线回归：`node --test scripts/bench/eval-manifest.test.mjs`。

## 自动留档与离线体检

`longtask/launch_tl_mainminar.sh` 在 WSL 上启动已有 Harbor 环境。`MINAR_BENCH_HOME` 默认取当前用户主目录；`TLG_RUNNER_DIR` 可指定外部运行器及 minarbench 包目录，默认在脚本所在的 bench 目录查找。它先把整条队列放到后台，所有组共用一把本机文件锁，依次执行，不再同时争同一账号。另一次通过此入口启动的队列也等待这把锁。直接运行其他脚本、另一台电脑、脚本自行启动的后台任务均不在锁内。每轮用不同的运行标签；同名目录已存在则停止，不覆盖。宿主需 Node 24 和 `flock`，不改容器里的 Node。

每组在私有状态目录中生成 `<组>-<标签>.manifest/launch.json` 与 `finished.json`，包括声明的模型、强度、窗口与认证类别、Minar 二进制摘要、可选的构建提交、TTL、盲化槽位和启动时剩余额度百分比、墙钟耗时、退出码和停止类别。非 Minar 驱动的认证和构建不冒充已验证。只读唯一的 `<作业>/<试次>/verifier/reward.txt`（0 到 1）。没有成绩、多个试次、评测中断或仅退出码为零都不能视为通过。槽位和额度由操作者声明，不是实时查询。单次运行须用独立目录，不把多轮共用的目录拿来配对。

- `MINAR_AUTH=oauth|apikey`，`MINAR_AUTH_FILE` 指向宿主私有目录中的非空、root 所有、0600 普通文件，不允许符号链接。默认分别是 `$MINAR_BENCH_HOME/.secrets` 目录里的 `minar_oauth` 和 `minar_test_api_key`。OAuth 不再从仓库目录读取；禁止把令牌写入参数、清单或日志。Minar 容器只读挂载，Rust 桥接启动时传给子进程。需重建包含文件模式的 Minar 后端，再用该入口。挂载不是进程级隔离，**只允许可信的隔离测试镜像**。
- `TLG_ACCOUNT_SLOT=slot_01`（两位数字的本地匿名代号，不能填账号）、`TLG_QUOTA_PCT=90`（0–100）、`MINAR_STAGE_COMMIT`（40 位小写提交）、`MINAR_CACHE_TTL_SECS`（整数秒）可选。不得把实际账号当代号。不要在多个组共享同一份额度读数，把每个组独立启动。
- 如指定 `MINAR_EVAL_SPEC`，Minar 启动前还会生成上述 `plan.json`，核对模型、强度、认证、上下文、提交和 TTL 声明。字段不一致就不启动。上述 `actual` 命令增加 `--launch path/to/finished.json`，对账实际构建与声明，生成有结果的清单；原有不带 `--launch` 的命令仍可用于探索性对比。
- 只看计划，不触发模型：`TLG_DRY_RUN=1 TLG='cc minar' bash scripts/bench/longtask/launch_tl_mainminar.sh preview v6s`。其他外部组的私有启动器不在此仓库内，不能据此声称其凭据处理已经检查。

从新版本 Minar 的**用量明细 → 运行体检**查看本轮时间线。点响应色块看该条计数，点击“设为对比基准”再打开另一轮用量明细即可比较。基准只保留在当前页面的 RPC 客户端内存。响应按运行和供应商返回的标识去重；只统计主模型，批量宽度仅指模型显式调用的工具数，不分析脚本内部操作。Claude SDK 记录首帧至末帧，直连 Anthropic/Responses 为派发至响应终点，不混算两种时长。批次提示只记录实际保留的高上下文提示；冷却标记需有对应拒绝事件。最多显示 2048 条响应和 2048 个标记，缺失、截断或汇总计量与样本未对齐时不推算总价。Claude 订阅按本地参考表短缓存价格折算长短两种写入，API 按确有记录的 TTL 分价；没有价格或不适用的路由不能算成免费。没有任何账单或扣额查询。

离线 `actual` 的 `evidence.metrics.responses` 使用同一批响应证据，只输出相对时点、分类、批量宽度、计数、换窗和提示标记。每个会话最多导出 10000 个主模型样本。对照实验按 spec 的共同费率表折算，**不要将订阅和 API 的费率表混用**。旧数据、崩溃前未结算的回合、不报 ID 的供应商均可能只有聚合计量。不会用日志行数、HTTP 尝试、工具条数、partial 或 final 行数填补响应数。

## 单变量复验

1. 预先锁定构建（或把构建本身作为唯一变化）、任务/判分脚本与镜像、路由、匿名槽位、模型、思考强度、缓存 TTL 和冷/热启动、上下文与费率表。两边都保留同一份台账；只切换所测机制是否被消费。不为固定题目调整提示，不以单组成绩为省费依据。
2. 每组至少三次，交错顺序（如 AB、BA、AB），按实际发生顺序逐轮归档，费用、得分、耗时、响应数看中位数和范围。保留失败和超时，先对比得分再看成本；待重跑或不完整的对照不能混进正式结论。
3. 用已收集的实际清单离线汇总（不启动模型）：

   ```sh
   node scripts/bench/eval-manifest.mjs repeat --change feature:receipt_facts \
     --base a1.json --candidate b1.json --base a2.json --candidate b2.json \
     --base a3.json --candidate b3.json
   ```

   少于三组完整配对、缺同时点启动证据、重复或重叠运行、换槽、控制组或实验组内部漂移均不汇总。没有已核对响应数或定价记录时，对应统计为 null。清单哈希用于检查意外漂移，不提供防伪证明。
4. 通用性测试用另一道未参与调参的长题：前段只读与检索，后段改动、测试并恢复。比较每阶段前后单发连击、批量宽度、换窗、无工具回复、失败/重做、缓存和最终验收，不根据固定批量数判好坏。不得把项目偏好写入跨会话记忆。

离线回归：`node --test scripts/bench/*.test.mjs`，全部为临时目录生成的合成数据，未运行任何真实评测。
