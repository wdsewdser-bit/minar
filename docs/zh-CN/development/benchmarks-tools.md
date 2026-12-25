<!-- source: docs/development/benchmarks-tools.md e85cd6681eb7 -->

[English](../../development/benchmarks-tools.md)

# 评测工具

这一页介绍 `scripts/bench` 里的脚本。它们帮你弄清楚：一个改动是真的让 Minar 更好或更便宜，还是只是运气好。我们用它们测出的结果在[评测](../benchmarks/README.md)里。

脚本需要 Node.js 24，不需要安装任何包。除了[长任务](#长任务)，它们不启动模型，不需要账号和网络，只读取你指定的文件。请在仓库的根目录里运行。

| 主题 | 一句话 |
|---|---|
| [比较两次运行](#比较两次运行) | 记下一次运行由什么组成，并拒绝不公平的比较 |
| [两个通道，同一个任务](#两个通道同一个任务) | 从多少个任务起，另一个通道更便宜？ |
| [缓存的价格](#缓存的价格) | 三个公式 |
| [交接文字](#交接文字) | 在六种固定的情形里，新窗口收到多少文字 |
| [长任务](#长任务) | 依次启动要跑几个小时的任务 |

## 比较两次运行

`eval-manifest.mjs` 记下一次运行由什么组成：任务、程序、模型、设置和价格。这份记录叫作清单（manifest）。之后，脚本比较两份清单。你只想测量一处不同，如果它们还有别的不同，脚本就拒绝比较。

它适用于这样的运行：每个任务都有自己的 Minar，其中只有一个会话，没有子代理。

1. 在一个文件里描述这次运行，例如 `base.json`。下面的值只是例子：

   ```json
   {
     "task_id": "my-task",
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

2. 运行之前，先保存计划。任务是一个文件夹，采用 [Harbor](https://github.com/harbor-framework/harbor) 的格式：

   ```sh
   node scripts/bench/eval-manifest.mjs plan --spec base.json --task path/to/task --binary path/to/harness > base-plan.json
   ```

3. 运行之后，从这个 Minar 的数据库里读出实际发生的事：

   ```sh
   node scripts/bench/eval-manifest.mjs actual --plan base-plan.json --spec base.json --task path/to/task --binary path/to/harness --db path/to/harness.sqlite --session ses_example > base-actual.json
   ```

4. 另一次运行也照样做一遍，然后比较。`--change` 写明唯一的不同：`stage` 表示另一个构建，`feature:<name>` 表示一个功能开关。

   ```sh
   node scripts/bench/eval-manifest.mjs compare --base base-actual.json --candidate new-actual.json --change feature:receipt_facts
   ```

退出码 0 表示比较是公平的，2 表示这两次运行不能比较，1 表示参数或文件有错。退出码是 2 时，`issues` 列出原因，并且不显示费用。

只有一对说明不了什么。`repeat` 至少需要三对，它输出中位数和范围：

```sh
node scripts/bench/eval-manifest.mjs repeat --change feature:receipt_facts --base a1.json --candidate b1.json --base a2.json --candidate b2.json --base a3.json --candidate b3.json
```

它只接受完整的运行，它们在时间上不能重叠，还要用同一个账号。这些信息来自[启动脚本](#长任务)的记录，用 `--launch path/to/finished.json` 交给 `actual`。

### 清单能证明什么

| 从文件里读出来的 | 只是你在描述里写的 |
|---|---|
| 任务、任务的测试和程序的哈希 | 容器镜像和提交 |
| 主模型的通道、名称、token 数和重试次数，来自数据库 | 上下文上限、缓存能存多久、冷启动还是热启动 |
| 读取时的功能开关 | 账号是怎样登录的 |

费用是 token 数乘以你在描述里写的价格，不是账单。如果某个数字缺失，或者只是估计出来的，费用就是 `null`，绝不会是零。输出里没有消息、本机路径和会话 ID。即便如此，数据库和描述文件也不要公开。

### 公平测试的规则

- 第一次运行之前，除了要测试的那一处，把其他一切都固定下来。
- 每一边至少运行三次，并且交替进行：A B、B A、A B。
- 失败的运行也要算进统计。先看质量，再看费用。
- 不要为了迎合某个任务去改提示词。再用另一个任务检验结果，它必须是你做改动时没有用过的。

## 两个通道，同一个任务

`route-break-even-cli.mjs` 回答这样的问题：“另一个通道做每个任务都更便宜，但它的缓存是冷的。什么时候换过去才划算？”它只做计算，不知道任何价格，也不改任何设置。

复制 `scripts/bench/route-break-even.example.json`，填上你的数字，然后运行：

```sh
node scripts/bench/route-break-even-cli.mjs my-worksheet.json
```

如果用 `-` 代替文件名，脚本就从标准输入读取。

| 字段 | 填什么 |
|---|---|
| `workload` | 要看多少个小时，以及你预计每小时做完多少个任务。数的是任务，不是请求 |
| `effective_route` | 真正发送请求的通道、模型和强度。不知道就填 `null` |
| `billing` | `direct_api_usd`：价格按每百万 token 计；`subscription_weighted`：单位由你自己定。单位相同才能比较 |
| `event_costs` | 冷启动、做完一个任务、刷新一次缓存、一次失败的尝试、重做一个任务，各要多少费用。可以各填一个数，也可以按类别填 token 数 |
| `frequencies` | 刷新、失败的尝试和重做，各自多久发生一次 |
| `sensitivity` | 可选：换几种频率，做同样的计算 |

`null` 表示“不知道”，结果也就是未知的。`0` 表示真的没有费用。计算方法是：

```text
每小时费用  = 每小时任务数 × (做完一个任务 + 失败次数 × 单次费用 + 重做次数 × 单次费用) + 每小时刷新次数 × 单次费用
总费用      = 冷启动 + 小时数 × 每小时费用
```

在例子里，通道 B 开始时多花 3 个单位，之后每小时节省 0.6 个单位。过了 5 小时，也就是做完 20 个任务之后，它更便宜。这个结果假定所有比率都不变。如果变了，请重新计算。

## 缓存的价格

这些公式帮你评价对提示词的改动。价格都按每百万 token 计：U 是普通输入，R 是从缓存读取，W 是写入缓存。

**一个请求**：

```text
费用 = (普通输入 × U + 缓存读取 × R + 缓存写入 × W + 输出 × 输出价格) / 1,000,000
```

要用真正发送请求的那个通道的价格，W 也要用对：缓存存得越久，W 越高。推理 token 不要再算一遍，它们已经包含在输出里。

**把固定的文字移进缓存**：一段 P 个 token 的文字要发送 N 次。放在缓存外面，费用是 `P × N × U`。放进缓存里，如果后面的请求中有 h 这么大的比例能在缓存里找到它：

```text
费用 = P × (W + (N − 1) × (h × R + (1 − h) × W))
```

符合下面的条件时，用缓存更便宜：

```text
h > N / (N − 1) × (W − U) / (W − R)
```

如果 U = 1、R = 0.05、W = 1.25，那么总共两个请求时，后面的请求要有超过 41.67% 在缓存里找到这段文字；总共九个请求时，要超过 23.44%。如果 W = 2.5，两个请求无论如何也不会更便宜。

**换通道**：通道 A 的缓存是热的，每个请求 $0.08。通道 B 更便宜，但缓存是冷的：第一个请求 $0.60，之后每个 $0.05。这些价格是虚构的。

| 请求数 | A | B |
|---|---|---|
| 8 | $0.64 | $0.95 |
| 19 | $1.52 | $1.50 |
| 20 | $1.60 | $1.55 |

从 19 个请求起，B 花得更少。但如果 B 失败了，A 还得把任务重做一遍，两边的费用就都要付。请求数是 20 时，B 的成功率要超过 96.875% 才划算。

订阅没有每个 token 的价格。这时请比较用掉的额度比例，并且用同一个账号来测量。

## 交接文字

`continuation-eval.mjs` 把六种可能开始[新窗口](window-design.md)的情形各演一遍，测量 Claude 会收到的文字。它用的是真正的 Claude 桥接程序，但服务、Claude 程序和所有回答都换成了固定的替身。

```sh
node scripts/bench/continuation-eval.mjs
```

每种情形演三次：只有用户的要求（总是 72 字节）、正常的交接文字，以及改动一处之后的交接文字。改动的那一处，是账本里多一个 `progress_seq`，或者留在旧窗口里。下面的数字是文字的字节数，不含固定的指令：

| 情形 | 正常 | 改动之后 | 说明什么 |
|---|---|---|---|
| 快到上限时，有一条笔记被拒绝 | 1483 | 1533 | 两种文字都带上最后检查过的结果，只带一次，被拒绝的笔记完全不带 |
| 检查过的结果比最后八次工具调用更早 | 1717 | 1821 | 多了 104 字节，但是结果在里面 |
| 只差一份简短的报告 | 1483 | 无 | 留在旧窗口里，不需要文字 |
| 同上，但是到了上限 | 1483 | 1483 | 两种都会换窗 |
| 检查之后，文件有改动 | 1737 | 1754 | 过时的结果不会重复 |
| 项目有改动，但这个文件没有 | 1717 | 1821 | 原来的文字保持不变，但不再算作证据 |

这能说明文字送到了，里面有什么。它不能说明模型接下来做得好不好。要弄清楚这一点，请按前面的方法比较真实的运行。

## 长任务

[评测](../benchmarks/README.md)里的长任务在 Linux 上运行，或者在 Windows 的 WSL 里运行，用的是 [Harbor](https://github.com/harbor-framework/harbor) 启动的容器。`scripts/bench/longtask/launch_tl_mainminar.sh` 让这些运行排队，这样绝不会有两个同时使用一个账号。**这些运行会向模型发送请求，要花钱或者用掉额度。**

任务本身，以及其他助手的启动脚本，都不在这个仓库里。启动脚本可以当作样板；如果你有同样格式的任务，也可以直接用。

下面的命令显示计划，但什么都不启动：

```sh
TLG_DRY_RUN=1 TLG=minar bash scripts/bench/longtask/launch_tl_mainminar.sh preview v6s
```

对每次运行，启动脚本都写下 `launch.json` 和 `finished.json`：模型、强度、上下文上限、程序的哈希、时间、退出码和得分。没有得分的运行算失败，哪怕退出码是 0。每次运行都要有自己的名字；启动脚本绝不会覆盖以前的运行。

| 变量 | 含义 |
|---|---|
| `TLG` | 运行哪些助手，例如 `cc minar` |
| `MINAR_BENCH_HOME` | 存放任务和结果的文件夹。默认是你的用户目录 |
| `MINAR_AUTH` | `oauth`（订阅）或 `apikey` |
| `MINAR_AUTH_FILE` | 存放令牌或密钥的文件。它必须属于 root，而且别人都不能读 |
| `TLG_ACCOUNT_SLOT` | 代表账号的代号，例如 `slot_01`。绝不要写账号的名字 |
| `TLG_QUOTA_PCT`、`MINAR_STAGE_COMMIT`、`MINAR_CACHE_TTL_SECS` | 写进记录的备注：剩余额度、提交、缓存能存多久 |
| `MINAR_EVAL_SPEC` | [比较两次运行](#比较两次运行)里的描述文件。有了它，启动脚本会自己写计划，如果有什么对不上就停下来 |

令牌以只读方式挂载到容器里。只使用你信任的容器：里面的程序读得到它。
