# Minar 离线评测指纹

适用于**每题一个隔离的 Minar 主会话，未启动子会话**。使用 Node 24，无需依赖安装、Harbor、模型、密钥或联网。不会启动评测，不会读取聊天正文；实际清单只读显式提供的 SQLite 快照，拟合差异用固定夹具验证。建议把 spec、清单、真实数据库和轨迹存放在私有目录，不提交公开仓库。

1. 跑评测**之前**，为每组选一个 spec，保存 plan：
   ```sh
   node scratch/bench/eval-manifest.mjs plan --spec baseline-spec.json \
     --task path/to/harbor-task --binary path/to/staged/bin/harness > baseline-plan.json
   ```
2. 评测结束后，从仍可读的隔离试验 SQLite 采集实际清单。填入这次执行实际使用的 spec、题目和二进制，不要用 plan 替代实际配置；不一致会写入 `evidence.issues`：
   ```sh
   node scratch/bench/eval-manifest.mjs actual --plan baseline-plan.json \
     --spec baseline-spec.json --task path/to/harbor-task --binary path/to/staged/bin/harness \
     --db path/to/isolated.sqlite --session ses_recorded > baseline-actual.json
   ```
3. 两组实际清单才可比较。只允许一个预先声明的变化：
   ```sh
   node scratch/bench/eval-manifest.mjs compare --base baseline-actual.json \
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
  "features": {"receipt_facts": false},
  "usd_per_million": {
    "input_uncached": 3, "cache_read": 0.3,
    "cache_write_5m": 3.75, "cache_write_1h": 6, "output_total": 15
  }
}
```

- **已读取证据：** 分别哈希 Harbor 的 `task.toml`、`instruction.md`、`environment/`（题目输入）与 `tests/`（判分脚本），另哈希指定二进制。仅普通文件和目录；整个测试包含哪些外部资产仍由使用者决定。SQLite 记录核对已结算的主会话路由、计量条目、重试事件与采集时的特性快照。不会尝试读取密钥、原始轨迹、prompt，输出不含本地路径和会话/请求 ID。
- **仍是声明：** 容器镜像、构建 commit、上下文窗口、TTL、冷/热缓存和认证类别来自 spec，不冒充从历史计量表逐请求观测。比较前保持试验隔离；从采集时的配置不能倒推整段会话没改过配置。未知、预估、部分计量或未分配的 cache-write TTL 不按 0 计成本。若缺数据，`normalized_usd_by_component` 为 `null`。
- **不代表：** 归一成本不是实际扣款；`usage_rows` 和 `retry_events` 不是完整的请求次数；此工具不启动模型、不运行判分，不用一个配对证明因果，不做跨 harness 或含子代理成本归因。

离线回归：`node --test scratch/bench/eval-manifest.test.mjs`。
