# pothos-heart v0.6 — autobio 带依据，模型请求可附加字段

> 状态：已实现，版本 0.6.0。小改动，短稿。

## 0. 意图

pothos 在一个下游部署里跑着镜像同步，还没配模型。下一步接上模型、写出 autobio，由维护者在产品层的本人页面上验收质量。验收看的是「每条写的是不是素材里真有的」，所以页面上每条 autobio 要能展开，看到支撑它的事实与记忆原文。

pothos 这边因此要两样东西：

1. 本人端点 `GET /v1/autobio/{user_id}` 的每条带上依据原文。
2. 模型请求能附加供应商专有字段。例如直连 Venice 时，pothos 的提示词是自己的，要关掉 Venice 默认注入的系统提示词（`venice_parameters.include_venice_system_prompt = false`），原来的客户端发不出这个字段。

## 1. 目标、非目标、反目标

**目标**

- 本人端点每条 autobio 带依据：类型、id、原文，以及页面要用的少量标签（提到次数、领域、是否扮演）。
- `LLM_EXTRA_BODY` 配置：一个 JSON 对象，并进 concept、autobio、judge 三步的每一次模型请求。
- 发 `0.6.0`，README 与 OpenAPI 跟上。

**非目标**

- 不动 autobio 的选人、提示词、校验与写入。
- 不动判官、软打分、候选端点。
- 不加素材预算。首跑前先报素材量（§5），真装不下再另立项。
- 不做页面。页面、验收账号的 profile 推送、部署配置都在产品层（§4）。
- 事实本身的去重不在 pothos：engine 账本把同一件事的不同说法归组，见 eros-engine#574。

**反目标**（跑通了也算失败）

- 依据里出现 engine 已删的行。
- 附加字段改掉 pothos 自己的 `model`、`messages`、`temperature`。
- 为了验收给没有选择配对的真实用户生成 autobio。有 `match_profiles` 行就等于本人选择了配对（v0.3 §4），验收只推维护者指定的账号。

## 2. 约束

- MIT：不依赖任何 `eros_engine_*` crate；只读 `pothos.*`。
- API-first：先改 `#[utoipa::path]` 与 `ToSchema`。

## 3. 设计

### 3.1 依据从哪来：三种做法

| | 做法 | 取舍 |
|---|---|---|
| **A（选定）** | 本人端点每条直接带 `sources`，原文取自 pothos 镜像 | 页面一次调用就能渲染；响应变大，重度用户一条可能挂几十个来源；删除跟随镜像，最多晚一轮 sweep |
| B | 只给来源 id，产品层去 engine 取原文对上 | 原文只有 engine 一个权威；产品层要多拉记忆列表并自己做对应，事实超过分页上限的人对不上 |
| C | 另开按条取依据的端点，展开时再取 | 首屏不变；每展开一条一次请求，产品层要处理加载态 |

选 A：验收页要的是一次拿全；镜像本来就是派生副本，从它读原文不新增存储。

### 3.2 `GET /v1/autobio/{user_id}` 的新形状

每个 entry 加 `sources`，其余字段不变：

```json
{ "id": 123, "statement": "…", "status": "current", "as_of": "2026-10-14T…Z",
  "sources": [
    { "kind": "fact", "id": "…uuid…", "content": "…", "said_at": "2026-10-14T…Z",
      "last_said_at": "2026-11-02T…Z", "occurrences": 6, "domain": "relationship",
      "roleplay": false },
    { "kind": "memory", "id": "…uuid…", "content": "…", "said_at": "2026-09-30T…Z" },
    { "kind": "phrase", "id": "42", "content": "…", "said_at": "2026-10-01T…Z" }
  ] }
```

- `kind`：`fact`（`fact_mirror`）、`memory`（`memory_mirror`）、`phrase`（`observed_phrases`，只有 v0.4 之前写的条目会有）。
- `id`：字符串。fact、memory 是 engine 的 uuid；phrase 是 pothos 自己的行号。
- `said_at`：fact 取 `first_seen_at`，memory 取 `engine_created_at`，phrase 取 `first_seen_at`。
- 只在 fact 上出现的：`last_said_at`、`occurrences`、`domain`、`roleplay`（`evidence_type = 'roleplay_expression'`）。memory 与 phrase 上这几个键不出现（不是 `null`）。产品层可以拿 `domain` 套用自己的内容分级规则，拿 `roleplay` 打扮演标记。
- 顺序：`said_at` 从新到旧，同时刻按 `f:` / `m:` / `o:` 引用号排。
- 只返回镜像里还在的行：来源表对镜像是 `ON DELETE CASCADE`，engine 删掉的行随墓碑步骤离开镜像，也就离开依据。一条来源全被删掉的条目照样列出，`sources` 为空数组，`as_of` 为 `null`。
- `as_of` 与 `sources` 来自两次读取；一轮 sweep 或一次本人删除恰好落在两次读取之间时，这一次响应可能不一致，下一次请求即恢复。

### 3.3 `LLM_EXTRA_BODY`

- 值是一个 JSON 对象，例如 `{"venice_parameters":{"include_venice_system_prompt":false}}`。
- 浅合并进每次 `POST {LLM_BASE_URL}/chat/completions` 的请求体。`model`、`messages`、`temperature` 以 pothos 为准，附加字段里同名的键被覆盖。不设时请求体与之前逐字相同。
- 拒启：不是 JSON 对象（或不是 JSON）；或设了它但 `LLM_*` 三项都没设（照「只设一部分就拒启」的先例）。报错不回显值。
- 配置的 Debug 输出只列附加字段的键名，不列值：供应商可能在请求体里收凭证。
- 写在 `.env` 里要用单引号包住整个 JSON（dotenvy 会剥掉未加引号值里的双引号）；平台 secret 直接填裸 JSON。
- 三步共用一份。各步的模型名可以不同（`AUTOBIO_MODEL`、`JUDGE_MODEL`），但 base URL 只有一个，供应商也只有一个，一份附加字段就够。

## 4. 产品层的部分

- **部署**：镜像升到 `0.6.0`；要中文条目就覆盖一份 `pothos.toml`，`[autobio] language = "zh"`（镜像里的默认是 `en`，`POTHOS_WEIGHTS` 可指向别的路径）。
- **模型**：`LLM_BASE_URL`、`LLM_API_KEY`、`LLM_MODEL`，按需加 `LLM_EXTRA_BODY`。素材含性偏好与扮演内容，要选一个照实记录、不拒答的模型。
- **caller secret**：产品层调 pothos `/v1/*` 用 `POTHOS_CALLER_SECRET`，pothos 与产品层两边配同一把。
- **验收账号**：只给维护者指定的几个账号 `PUT /v1/profiles/{user_id}`，`active: false`（预览，不进配对池）。
- **页面**：本人路由读 `GET /v1/autobio/{user_id}`，按章节列当前条目（陈述、状态、时间），每条「依据」可展开，显示 §3.2 的来源原文。`404 not_in_pool` 或 `no_autobio_yet` 时整块不出，其他用户的页面不变。内容分级照产品层既有规则，`intimacy`、`roleplay` 两节与相应领域的 fact 来源一并处理。只读：删一条 autobio 并不删除 engine 里的素材，验收期不引入这层语义。

## 5. 首跑

- 接上模型后，概念归类先跑现有的短语：每批 40 个，按 `CONCEPT_MAX_PER_TICK`（默认 200）一轮轮走完。
- autobio 只给推过 profile 的验收账号写，每人一次调用。推 profile 之前，先按这几个账号报素材量（事实与记忆的条数、总字数、估算 token）。某人装不下就停下来报告，不自动切分。
- 跑完一轮就停，样本由维护者在页面上读。改提示词或换模型是新一轮，按 README 的重建步骤来。

## 6. 测试

TDD，`#[sqlx::test]` 真实 Postgres，模型用 wiremock。钉住的：

- 本人端点：三种来源各自的字段与顺序；memory、phrase 上没有 fact 专属键；扮演事实标 `roleplay: true`；来源被删（镜像行删掉）后不再出现，条目仍在、`sources` 为空、`as_of` 为 `null`。
- `LLM_EXTRA_BODY`：请求体带上附加字段；同名的 `model`、`messages`、`temperature` 以 pothos 为准；不设时请求体只有那三个键；非对象与非 JSON 拒启；缺 `LLM_*` 拒启；`.env.example` 里那行示例取消注释后经 dotenvy 读入能启动；Debug 不出现附加字段的值。
- 条目与依据的质量不写断言，由维护者在页面上读。
