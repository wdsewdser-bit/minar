# Minar 评测结果

[短任务逐题数据](./short-results.json) · [长任务逐轮数据](./long-results.json) · [项目首页](../../README.md) · [安全假设](../../SECURITY.md)

> Each row represents one trial. Costs are normalized estimates, not charges. Incomplete trials are neither failures nor zero-cost completions.

## 短任务：30 道选题

每格为**通过数 / 有判分的题数**。这是两个套件的选题，不是完整榜单。各配置每题只列一次，不按不同配置的最好成绩拼分。

| 配置 | Terminal-Bench 2.0 | SWE-bench Verified | 合计 | 未完成 | 折算费用（美元） |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cc-no-subagents` | 9/10 | 16/20 | 25/30 | 0 | 2.7614 |
| `minar-no-subagents` | 10/10 | 16/20 | 26/30 | 0 | 2.2548 |
| `cc-subagents-enabled` | 10/10 | 16/20 | 26/30 | 0 | 2.8093 |
| `minar-subagents-enabled` | 9/10 | 17/20 | 26/30 | 0 | 3.1774 |
| `freehand` | 10/10 | 16/20 | 26/30 | 0 | 2.0192 |
| `pi` | 9/10 | 17/20 | 26/30 | 0 | 2.4542 |
| `minar-main-regression` | 10/10 | 17/20 | 27/30 | 0 | 2.9267 |
| `minar-verify-receipt` | 10/10 | 16/20 | 26/30 | 0 | 2.5667 |
| `minar-edit-local` | 8/10 | 14/18 | 22/28 | 2 | 2.1363 |

- `cc` 表示 Claude Code。允许子代理不代表每道题都使用了子代理。Freehand（E 组）采用更正后的费用记录。D′ 是局部复测，不单列为完整轮次。
- `minar-edit-local` 的 `pydata__xarray-7393` 和 `pylint-dev__pylint-8898` 未完成。该行费用仅合计其余 28 题，不应直接与 30 题总额比较。逐题比较须取两组均有判分的同一批题。

## 长任务：TinyLedger V6s

同一长任务的各次运行单独列出。保留评测器给出的原始分数（满分 1），不把部分得分转为二元通过率。任务材料不随结果发布。

| 配置与轮次 | 原始分数 | 折算费用（美元） |
| --- | ---: | ---: |
| `minar-baseline-r1` | 0.9918 | 24.7720 |
| `minar-batch-r2` | 1 | 22.5958 |
| `minar-main-r1` | 1 | 22.1387 |
| `minar-workstyle-r1` | 1 | 19.5611 |
| `cc-r1` | 0.992 | 23.2303 |
| `cc-r2` | 0.9918 | 18.4222 |
| `pi-r1` | 1 | 38.1529 |

Claude Code 两轮的费用一高一低，Minar Workstyle 的单次费用介于两者之间。不同构建和单次运行的波动都可能影响结果，不能据此推算稳定节省比例，也不能把差异全归因于某项功能。

## 计价与数据范围

`estimated_cost_usd` 是按各套件统一费率折算的美元估算值，不是实际扣费或订阅额度。表格先按明细求和，再保留四位小数。两类任务的费率不同，不跨表合计。

| 每百万 token 的美元单价 | 未缓存输入 | 缓存写入 | 缓存读取 | 输出 |
| --- | ---: | ---: | ---: | ---: |
| 短任务 | 2 | 2.5 | 0.10 | 10 |
| TinyLedger V6s | 4 | 5 | 0.20 | 20 |

长任务中，Claude Code 按 CLI 最终用量重算，缓存写入使用表中的统一单价。pi 的计量层与其他组不同，不能把网关事件数当作模型请求数或计费笔数。

数据仅包含 `suite`、`task`、`variant`、`score`、`estimated_cost_usd` 和 `result`。短任务的 `passed` / `failed` 分别对应 1 / 0；`incomplete` 的分数和费用均为 `null`。长任务的 `scored` 表示有原始分数。未附题面、执行记录或测试素材。

在仓库根目录运行 `node --test scratch/bench/public-results.test.mjs` 即可离线核对字段、题目、配置和表格汇总，不会重跑评测。
