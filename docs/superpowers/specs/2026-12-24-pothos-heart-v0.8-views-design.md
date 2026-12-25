# pothos-heart v0.8 — 改读观念，自述退役

> 状态：已实现，版本 0.8.0。对应 issue #2。
> 对照：eros-engine `v3.3`（`5ba85cda`，crate 版本 3.3.0）；pothos-heart `main` `d77b73a`（v0.7.0）。
> 标记：自述退役、软打分只比话题而立场交给判官、去掉 deal-breakers 这条硬筛，是维护者在三组做法里选定的（§3）。其余是本稿的设计，其中会改变对外行为的几项列在 §3.4。

## 0. 意图

eros-engine v3.3 删掉事实账本和用户画像，改为每个用户一份有上限的**观念**（view）：一句立场，分七类，带 engine 算出的信心度。pothos 读的三条流里有两条随之消失：

| pothos 现在读的 | v3.3 |
|---|---|
| `GET /svc/v1/insights/changes`（软打分的 `interests`、`personality_traits`，硬筛的 `deal_breakers`） | 删除 |
| `GET /svc/v1/facts/changes`（自述的主要素材） | 删除 |
| `GET /svc/v1/memories/changes` | 保留，只出共用记忆；处境与健康不再导出 |
| `GET /svc/v1/insights/deletions`、`GET /svc/v1/rows/deletions` | 保留；行级墓碑的种类变成 `memory` 与 `view` |
| `GET /svc/v1/views/changes`（`x-views-export-secret`） | 新增 |

v0.7 不改就对着 v3.3 跑，sweeper 每轮在两条已删的路由上报错，软打分只剩地理，硬筛的第三条腿和自述都没有新素材。

v0.8 把 pothos 换到新的来源上：**镜像观念；软打分比两个人的观念落在哪些话题上；判官直接读两个人的观念与共用记忆；自述整个退役。**

## 1. 目标、非目标、反目标

**目标**

- sweeper 对着 v3.3 的 engine 完整跑通：墓碑、记忆、观念、话题归类、判官。
- `GET /v1/match/candidates` 的分数来自观念的话题重合加地理，`chemistry` 来自读过双方观念的判官。
- 本人在 engine 删掉一条观念或记忆，下一轮 sweep 之后 pothos 不再用它。
- 旧来源留下的数据（画像短语、账本事实、自述条目）从 `pothos.*` 里删除。
- 发 `0.8.0`，README、`.env.example`、`pothos.toml` 跟上，README 的 engine 版本下限改为 v3.3。

**非目标**

- 把旧画像、旧账本或旧自述转成任何新数据。
- 用户自填的硬条件（deal-breakers）与社会信息。产品要用时走 `PUT /v1/profiles`，另立项。
- 按用户征得同意才使用某一类观念（性癖、政治与宗教立场）。现在只有部署级的开关（§4.5）。
- 让分数区分「立场相同」与「立场相反」，或者识别互补。这是判官的事。
- 高档观念比中档权重大；跨类别的话题重合。
- 合并重复的记忆。engine 的合并层在 v3.3.1 之后。
- 兼容 v3.3 之前的 engine。

**反目标**（跑通了也算失败）

- 没有 `active` 的 `match_profiles` 行的用户，有任何一条观念或记忆被送进模型。
- 处境、健康这类社会信息的记忆进了判官的输入。
- 低、过去或没有信心度的观念参与打分，或者出现在判官的输入里。
- 有人因为一条观念被从候选里剔除。
- 本人删掉的观念或记忆，在下一轮 sweep 之后仍然支撑着一个 `chemistry`。
- 对外把话题重合说成「两人想法一致」。

## 2. 约束

- MIT：不依赖任何 `eros_engine_*` crate；只读写 `pothos.*`。
- 观念流每行只有 `id`、`user_id`、`category`、`statement`、`level`、`updated_at`。依据、强度、净剧情数都不出 engine。
- `level` 在读流的那一刻由 engine 计算。有三种变化不会让行重新出现：消息被删、关系被归档导致依据减少，以及 engine 改了信心度的规则。engine 没有配 `[tasks.view_extraction]` 时 `level` 是 `null`。
- 观念的陈述是一句完整的话，两个用户几乎不会写出相同的句子，所以没有模型就没有话题可比。
- 记忆流的旧行保留旧标签；v3.3 起的新行，`metadata.domain` 只会是 `romance`、`everyday`、`limit`、`other` 之一（`circumstance` 与 `health` 是专属记忆，不导出）。
- 现用模型只会新增，几乎不改写、不合并（在一个下游部署上，v0.7 的自述 1,200 件素材写出 955 条，改写与退役都是 0；engine 的观念提取 632 次调用里 `revise` 8 次）。设计不能指望模型替我们并拢内容。
- 没有灰度。engine v3.3 的 migration 删表之后退不回 v3.2，pothos 的 `0007` 同样退不回 0.7。

## 3. 做法

### 3.1 自述去留

| | 做法 | 取舍 |
|---|---|---|
| **A（选定）** | 自述退役。判官直接读双方的观念与共用记忆 | 观念已经是合并过、有上限、本人可删的陈述，同一件事不再存第二份；少一次按人的模型调用。产品层展示自述的地方要撤掉 |
| B | 自述保留，素材换成观念加记忆，章节改成七类加日常 | 判官的输入不变。但是模型多半把观念一比一抄成条目，每人仍要一次调用 |
| C | 观念直通判官，自述只整理记忆 | 两套输入并存；记忆的去重 engine 之后自己做 |

### 3.2 软打分比什么

| | 做法 | 取舍 |
|---|---|---|
| **A（选定）** | 话题选人，判官判立场。每条观念归到至多 3 个话题；分数是按类加权的话题重合加地理 | 「信婚姻」与「不信婚姻」、「主导」与「被带着走」都落在同一话题上，于是进入判官，由它读原句判断是一致、互补还是冲突。前 `JUDGE_TOP_K` 名之外的冲突不会被发现 |
| B | 话题再标赞成或反对，同向加分、反向扣分 | 不靠判官也能压低冲突。但是很多观念不是赞成或反对；互补的一对容易被标成反向而扣分 |
| C | 不归话题，只按地理排，前 K 名全交判官 | 省掉归类这一步。谁进判官与观念无关 |

### 3.3 「不能接受的事」

| | 做法 | 取舍 |
|---|---|---|
| **A（选定）** | 去掉硬筛的 deal-breakers。冲突由判官的 `poor` 表达：排到最后，不剔除 | 硬筛只剩性别与年龄。用户自填的硬条件等产品要用时再加 |
| B | 把高档观念里表示拒绝的当成 deal-breaker，继续在 SQL 里剔除 | 一条从角色扮演推断的观念就能让一个真人从候选里消失，而在一个下游部署的留出剧情里，高档观念的再现率是 56% |
| C | 现在就给 profile 加自填的 `deal_breakers` | 目前没有表单会填它 |

### 3.4 本稿自定、会改变对外行为的几项

1. v0.8 只支持 v3.3 及以上的 engine。观念流答 404 或 403 时跳过那一步并告警，其余照跑。
2. 只有中、高两档观念可用；其余照样镜像，不参与任何计算。
3. 权重为 0 的类别整类关闭：不归话题、不打分、不给判官。
4. 话题归类与判官都只处理 `active` 的 profile；镜像仍是全量。v0.7 的自述对 `active: false` 的用户也写，用来预览；自述退役后没有可预览的内容，暂停的用户不再有任何内容送进模型。
5. 请求者自己没有可用观念时，`reason` 是 `no_views_yet`，候选照常返回（只按地理排）。v0.7 在对应情形返回空列表。
6. 旧数据在 `0007` 里直接删除，不留备份表。
7. 观念流每天从头重读一遍，用来更正滞后的 `level`。
8. 判官读的记忆只取 `romance`、`everyday`、`limit`、`other` 四个 domain，每个 domain 取最新的若干条。
9. 一条够档的观念降档或被删，这个用户的 verdict 全部删除，`chemistry` 回到 `null`，等下次重判（§4.9）。
10. 话题归类的请求被供应商拒绝时，那一批逐条重发；单独一条仍被拒绝的观念记为「不参与」，前提是同一批里至少有一条得到了答复（§4.6）。

## 4. 设计

### 4.1 名词

| 名词 | 定义 |
|---|---|
| **观念** | engine 导出的一行：一句陈述、一个类别（`values`、`love`、`life`、`friendship`、`world`、`kink`、`taste`）、一个信心度（`past`、`low`、`mid`、`high` 或 `null`） |
| **够档** | 信心度是 `mid` 或 `high` |
| **可用观念** | 够档，类别是七类之一且权重大于 0 |
| **话题（concept）** | 一条观念谈的是什么，不含立场。沿用 v0.2 的概念表与标签规则 |
| **可用记忆** | `metadata.domain` 归到 `romance`、`everyday`、`limit`、`other` 的镜像记忆（§4.4） |
| **池内用户** | `match_profiles` 行的 `active` 为真的用户 |

### 4.2 一轮 sweep

次序固定。镜像的步骤失败只记日志，不拦后面的步骤；两步墓碑里有一步失败（包括 404 与 403），这一轮就不跑话题归类与判官，免得把本人已经删掉的内容送进模型：

1. 用户级墓碑（`/svc/v1/insights/deletions`）。
2. 行级墓碑（`/svc/v1/rows/deletions`）。
3. 记忆（`/svc/v1/memories/changes`）。
4. 观念（`/svc/v1/views/changes`）。
5. 话题归类（需要 `LLM_*`）。
6. 判官（需要 `LLM_*`）。

前三步用 `ENGINE_EXPORT_SECRET`，观念用 `ENGINE_VIEWS_SECRET`。画像流、事实流和自述这三步删除。

### 4.3 观念镜像

`EngineClient::view_changes(since, after_id)`：`GET /svc/v1/views/changes`，头 `x-views-export-secret`，游标 `(updated_at, id)`，与记忆流同一套翻页与 5 秒回退。

- 没有配 `ENGINE_VIEWS_SECRET`：这一步不发请求。
- engine 答 404（版本太旧，或者没有配 `VIEWS_EXPORT_SECRET` 也没有主密钥）：跳过，warn 日志，写明该查什么。
- engine 答 403（设了 `SUPER_SECRET` 或 `ADMIN_SECRET` 的 engine 即使没配 `VIEWS_EXPORT_SECRET` 也挂着这棵子树，不认的密钥一律 403；密钥配错也是 403）：跳过，warn 日志，游标不动。
- 其他错误：告警，游标停在最后落库的一页。

每页一个事务，行与游标一起提交。一行的写法：

- 有 `view` 墓碑的 id 不写。
- 新 id 插入，`recorded_at = now()`。
- 已有的 id：`category`、`statement`、`level` 有任何一项不同才算变了，这时更新并把 `recorded_at` 设为 `now()`；`engine_updated_at` 每次都跟上（没变的行不重写）。
- `category` 或 `statement` 变了：删掉这条观念的话题归类（§4.6），等下一轮重新归。只变 `level` 不动归类。
- 一行原来够档、更新后不够档（降到 `low`、`past` 或变成 `null`），或者原来够档而 `category` 变了（它可能从开着的类别挪进了关着的）：在同一个事务里删掉这个用户的全部 verdict（§4.9）。
- `category` 不在七类之内的行照样存，不可用。

**每日重读。** 上一次从头读完的时间记在游标行上。距今超过 `VIEWS_REWALK_SECS`（默认 86400）或者从未读完过，这一轮就从 epoch 读起，读到 `next: null` 才记下时间；中途失败，下一轮仍从头读。重读靠上面的「有变化才更新」保持幂等：没变的行不动 `recorded_at`，判官的版本号也就不变。它更正两种滞后：依据减少后的降档，以及 engine 改了规则。`VIEWS_REWALK_SECS=0` 关掉重读。

### 4.4 记忆

镜像的写法不变。读的时候按 `lower(trim(metadata->>'domain'))` 归类，这张对照表只写在视图 `pothos.usable_memories` 里（§4.10）：

| 存着的标签 | 归到 |
|---|---|
| `romance`、`limit`、`other` | 自身 |
| `everyday`、`lifestyle`、`hobby`、`communication`、`technology` | `everyday` |
| 其余任何值，以及没有标签 | 不用 |

- 这张表只有四个 v3.3 的名字和四个冻结的旧标签。旧行里属于处境与健康的（`career`、`family`、`health` 等）即使没有被 engine 的迁移搬走，也不会被用到；属于观念范围的（`kink`、`sexuality`、`politics` 等）由观念代替。
- engine 以后新增的 domain 默认不用，要用得在这里加一行。
- engine 把没有标签的行读作 `other`；这里不用它们，因为旧行里没有标签的内容不可预期。

### 4.5 权重与类别开关

`pothos.toml`：

```toml
[weights]
kink = 0.3
love = 0.3
values = 0.1
life = 0.1
world = 0.1
taste = 0.1
friendship = 0.05
geo = 0.2

[geo]
city = 1.0
region = 0.6
country = 0.3

[concepts]
label_language = "en"

[judge]
language = "en"
```

- 八个权重都必填，非负，总和大于 0 且有限。缺一个就拒绝启动，所以沿用 v0.7 的 `pothos.toml` 起不来，必须改写。
- 起点的依据：在一个下游部署的历史上，只有 `kink` 与 `love` 两类观念分得出是谁的，`friendship` 与对照组分不开，其余四类条数太少。数值是起点，按真实读数再调。
- **某一类的权重设为 0，这一类就整类关闭**：它的观念不归话题、不打分、不进判官的输入。这是部署方不想让某类内容（例如 `kink` 或含政治与宗教立场的 `world`）参与配对时的开关。改了权重，已有的 verdict 有的会过期、有的不会（版本号只在被开关的那一类恰好握着这个人最新的可用内容时才变）：把一类关掉或重新打开之后都要清空 `pothos.pair_verdicts`，README 写明这一条。
- `[judge] language` 取代 `[autobio] language`，是判官写 rationale 用的语言。

### 4.6 话题归类

沿用 v0.2 的概念步骤，归类的对象从短语换成观念。

**取哪些**：池内用户的可用观念里还没有归类记录的，按 `recorded_at` 从旧到新，每轮至多 `CONCEPT_MAX_PER_TICK` 条，每次调用 40 条。

**输入**：整份词表，加上这一批的 `{i, category, statement}`。

**要模型做的**：每条给 0 到 3 个话题标签。

- 标签写这条观念谈的是什么，不带立场。「相信婚姻」与「不相信婚姻」都归到「婚姻」；谁主导、谁跟随归到同一个话题。
- 粒度是两个人会说「这件事我们都有自己的态度」的那一层。
- 词表里有意思相同的就复用，不管陈述用什么语言；没有才新造，用 `label_language`，至多 24 个字符。
- 没有可比之处的给空列表。
- 性方面的内容照实归，不拒绝、不软化。

**校验**逐条独立，标签规范化为小写去空白。超长的标签与带控制字符的标签丢掉，超过 3 个的只留前 3 个，剩下的就是这一条的归类（可以为空）。回复里没有这一条、或者同一个 `i` 答了两次，这一条留到下一轮。v0.2 把超长与超量也整条作废，在 temperature 0 下同一条会一直得到同样的答案，观念又不像短语那样能以原文参与匹配，所以改成能留则留。

**失败**：

- 供应商拒绝这次请求（401、402、408、429 之外的 4xx，例如内容审核；回复里没有内容或只有空白也算），或者回复读不出来（不是要的 JSON，例如模型用一段话婉拒）：这一批的观念在同一轮里逐条重发。单独一条仍被拒绝或仍读不出来的，写一条没有话题的归类记录，不再重试；换了模型之后想重试，删掉它的 `view_decisions` 行。这一轮接着做下一批。temperature 0 下同一批会一直得到同样的回答，留到下一轮只会让它每轮挡在前面。
- 逐条重发之后没有一条得到读得出来的答复（只有一条的那一批也算）：这是供应商或配置的问题（例如模型名写错，每个请求都是 404），不是这些观念的问题。什么都不记，这一轮的归类到此为止。重发之前这一批的主人都已离开池子、一条也没有发出去的，不算这种情况，这一轮接着做下一批。
- 其他失败（连不上、超时、401、402、408、429、重试后仍是 5xx）：这一轮的归类到此为止。

**记录**：一条观念一条归类记录（哪个模型、何时）；没有话题的归类记录表示「归过了，不参与」。记录与它的话题在同一个事务里写入，写入时这条观念的主人必须仍在池内，否则丢弃；发出调用之前也再查一次。

**没有模型**：不归类。没有归过类的观念不贡献话题，全都没归过时所有类别的重合都是 0，分数只剩地理；之前有模型时归好的话题照常参与。

### 4.7 硬筛与软打分

**硬筛**只剩双向的性别与双向的年龄窗口，规则与 v0.7 相同：缺数据不剔除任何人。

**一个人的话题集合**：对每个开着的类别，取他在这一类的可用观念的全部话题，去重。没归类的观念不贡献话题。

**分数**：

```
score = ( Σ_c w_c · overlap(A_c, B_c) + w_geo · geo_level ) / ( Σ_c w_c + w_geo )
overlap(X, Y) = |X ∩ Y| / min(|X|, |Y|)，有一边为空时是 0
```

`c` 取七个类别，地理的算法不变。

`GET /v1/match/candidates/{user_id}` 的一条候选：

```json
{ "user_id": "…", "score": 0.52,
  "scores": { "values": 0.0, "love": 0.5, "life": 0.0, "friendship": 0.0,
              "world": 0.0, "kink": 1.0, "taste": 0.0, "geo": 1.0 },
  "shared_concepts": { "love": ["marriage"], "kink": ["bondage", "power exchange"] },
  "geo_match": "city",
  "chemistry": "promising" }
```

- `scores` 总是带七类加 `geo`；关闭的类别是 0。
- `shared_concepts` 只列有重合的类别，每类的标签按字母序。它说的是两个人都在这些话题上有态度，**不表示态度相同**；文档与 OpenAPI 的描述都要这样写。标签可能是性方面的，展示与否是产品层的事。
- `shared_interests` 与 `shared_traits` 删除。
- 请求者不在池内或 `active: false`：`404 not_in_pool`，不变。
- 请求者没有可用观念：`reason: "no_views_yet"`，候选照常返回。`no_insights_yet` 删除。

### 4.8 判官

**谁会被判**：候选请求把前 `JUDGE_TOP_K` 名里没有新鲜成绩的配对入队，条件是双方各有至少一条可用观念。

**输入**，两个人各一份：

```json
{ "person_a": {
    "views":    { "love": [ { "statement": "…", "level": "high" }, … ], "kink": [ … ] },
    "memories": { "romance": [ "…" ], "everyday": [ "…" ], "limit": [ "…" ] } },
  "person_b": { … } }
```

- `views`：全部可用观念，按类别分组，高档在前，同档按 `engine_updated_at` 从新到旧。空的类别不出现。
- `memories`：可用记忆，按 domain 分组，每个 domain 取最新的 `JUDGE_MAX_MEMORIES_PER_DOMAIN` 条（默认 40）。空的 domain 不出现。

**提示词要讲清的**：

- 观念是从这个人与 AI 角色的角色扮演里推断出的倾向，不是履历。`high` 是在多个不同剧情里反复出现的，`mid` 是看起来如此。
- 记忆是他对 AI 角色说过的话：`romance` 是对感情的感受与期待，可能是对某个角色说的；`everyday` 是日常喜好；`limit` 是他说过不要对他做的事与希望的称呼；`other` 是其余的。
- 合适可以是相近，也可以是互补（例如一个想主导、一个想被带着走）。同一件事上立场相反算冲突。
- 四个档位与 v0.7 相同。只根据写出来的内容判断；材料少判 `unclear`，不因此判低。性方面的内容与其他内容同等对待，不拒绝、不软化。
- 用 `[judge] language` 写 rationale，并指出成绩依据的是哪几条。

**版本**：一个人的版本号是他的可用观念与可用记忆里最新的 `recorded_at`。成绩连同双方当时的版本号一起缓存；任一方版本号变了（新增了可用的观念或记忆，观念升档或改了陈述），下一次候选请求重新入队，旧成绩在重判之前继续显示。新出现的低档观念不在可用之列，不触发重判。内容减少走另一条路：直接删 verdict（§4.9）。至少有一条可用观念的人才有版本。

**同意**：发出调用之前再查一次双方都在池内（一次调用自己的重试不再查，重发的是同一段文字）；写成绩时在同一个事务里对双方的 profile 行加共享锁，有人已不在池内就不写。做法与 v0.7 相同，只是「在池内」从「有 profile 行」收紧为「`active`」，入队时的检查同样收紧。

rationale 只存库、不出接口，与 v0.7 相同：它引用了双方的观念与记忆。

### 4.9 删除与生命周期

| 事件 | pothos 做什么 |
|---|---|
| 行级墓碑，`kind = "view"` | 删镜像行（归类记录与话题随之级联删除），记下墓碑。被删的行够档，再删这个用户的全部 verdict |
| 行级墓碑，`kind = "memory"` | 删镜像行，记下墓碑。被删的行是可用记忆，再删这个用户的全部 verdict。从没镜像过的 id（专属记忆）只记墓碑 |
| 行级墓碑，其他 kind | 跳过 |
| 观念在镜像里从够档降到不够档，或者够档的观念换了类别（§4.3） | 删这个用户的全部 verdict |
| 用户级墓碑 | 删这个用户的观念镜像、记忆镜像、verdict 与队列 |
| `DELETE /v1/profiles/{user_id}` | 删 profile 行、verdict、队列，以及这个用户全部观念的归类记录。镜像留着 |

- **规则是一句话：判官可能读过的内容一减少，这个人的 verdict 就全删。** 降档那一刻已经删过，所以之后这条低档观念再被本人删除或被 engine 顶掉，不需要再碰 verdict：那时留着的 verdict 都是降档之后重判的，没有读过它。
- 删 verdict 之后队列里的配对留着；`chemistry` 在重判之前是 `null`。
- `active` 改成 `false` 不删任何东西，只是不再送模型；改回来接着用。
- 离开又回来的用户，观念在下一轮重新归类。
- 这些删除管不到的：新造的话题标签留在词表里（它不是任何人的原话）；随会话硬删而丢失的记忆没有墓碑。用户级墓碑会清掉后者里属于该用户的部分。

### 4.10 Schema（migration `0007`）

新增：

```sql
CREATE TABLE pothos.view_mirror (
    id                UUID PRIMARY KEY,                   -- engine 的观念 id
    user_id           UUID NOT NULL,                      -- 归属列，不加外键
    category          TEXT NOT NULL,
    statement         TEXT NOT NULL,
    level             TEXT,                               -- past | low | mid | high；NULL = engine 没有算
    engine_updated_at TIMESTAMPTZ NOT NULL,
    recorded_at       TIMESTAMPTZ NOT NULL DEFAULT now()  -- 本服务上一次存下变化的时间
);
CREATE INDEX idx_view_mirror_user ON pothos.view_mirror (user_id);

CREATE TABLE pothos.view_cursor (
    id              SMALLINT PRIMARY KEY DEFAULT 1 CHECK (id = 1),
    last_updated_at TIMESTAMPTZ,
    last_id         UUID,
    synced_at       TIMESTAMPTZ,
    full_walk_at    TIMESTAMPTZ                           -- 上一次从头读完的时间
);

-- 一条观念的归类记录；没有 view_concepts 行表示「归过了，没有话题」。
CREATE TABLE pothos.view_decisions (
    view_id    UUID PRIMARY KEY REFERENCES pothos.view_mirror (id) ON DELETE CASCADE,
    model      TEXT NOT NULL,
    decided_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE pothos.view_concepts (
    view_id UUID NOT NULL REFERENCES pothos.view_decisions (view_id) ON DELETE CASCADE,
    concept TEXT NOT NULL REFERENCES pothos.concepts (label) ON DELETE CASCADE ON UPDATE CASCADE,
    PRIMARY KEY (view_id, concept)
);
CREATE INDEX idx_view_concepts_concept ON pothos.view_concepts (concept);
```

删除：

- 视图 `user_concepts`、`autobio_versions`。
- 表 `autobio_observed_sources`、`autobio_memory_sources`、`autobio_fact_sources`、`autobio_entries`、`autobio_state`、`phrase_concepts`、`phrase_decisions`、`observed_phrases`、`insight_mirror`、`sync_cursor`、`fact_mirror`、`fact_cursor`。
- `concepts` 清空（旧词表是兴趣与性格的短语，不带进新词表）；`pair_verdicts` 与 `judge_queue` 清空（版本号的含义变了）；`row_tombstones` 里 `kind = 'fact'` 的行删除。

保留不动：`match_profiles`、`memory_mirror`、`memory_cursor`、`erasure_cursor`、`row_deletion_cursor`、`row_tombstones` 的其余行、`concepts` 的表结构、`pair_verdicts` 与 `judge_queue` 的表结构。

视图 `pothos.usable_memories`：`memory_mirror` 里按 §4.4 归得到 domain 的行，带上归好的 `domain`。判官的输入、版本号与行级墓碑都从它读，对照表不写第二份。

新表照 `0001` 起的做法收紧权限并开启 RLS。

### 4.11 配置

| 变量 | 变化 |
|---|---|
| `ENGINE_VIEWS_SECRET` | 新增，可选。没有它就不读观念。没有 `ENGINE_BASE_URL` 与 `ENGINE_EXPORT_SECRET` 却设了它，拒绝启动 |
| `VIEWS_REWALK_SECS` | 新增，默认 86400，0 关闭，至多 31536000（一年） |
| `JUDGE_MAX_MEMORIES_PER_DOMAIN` | 新增，默认 40，至少 1 |
| `ENGINE_FACTS_SECRET`、`AUTOBIO_MAX_PER_TICK`、`AUTOBIO_MIN_INTERVAL_SECS`、`AUTOBIO_MAX_MATERIAL_PER_CALL`、`AUTOBIO_MODEL` | 不再读取；留在环境里没有影响 |
| `CONCEPT_MAX_PER_TICK`、`JUDGE_TOP_K`、`JUDGE_MAX_PER_TICK`、`JUDGE_MODEL`、`LLM_*`、`SWEEP_*` | 不变 |

### 4.12 删掉的代码与接口

- 接口：`GET /v1/autobio/{user_id}`、`DELETE /v1/autobio/{user_id}/entries/{entry_id}`，以及 OpenAPI 的 `autobio` 标签。
- 模块：`autobio.rs`、`db/autobio.rs`、`routes/autobio.rs`、`db/facts.rs`、`db/mirror.rs`；`engine_client` 里的画像流与事实流；`sweeper` 里对应的三步。
- `db/autobio.rs` 里判官还在用的池内检查挪到 `db/profiles.rs`。

## 5. 上线与回滚

- **次序**：v0.8 可以与 engine v3.3 同时部署，也可以稍早或稍晚。engine 还是 v3.2 的那段时间，观念流答 404，pothos 只有地理分；engine 升到 v3.3 之后的下一轮 sweep 开始镜像观念。
- **engine 一侧要有的**：pothos 读的那台 engine 设了 `VIEWS_EXPORT_SECRET`，并且带着 `[tasks.view_extraction]` 这一段。没有这一段，导出的 `level` 全是 `null`，pothos 一条都不用。
- **首轮会发生什么**：engine 的 `0105` 为搬走或删掉的处境与健康行各写了一条 `memory` 墓碑，pothos 在第一轮行级墓碑里把它们从镜像删掉。观念流从头读起；engine 只对 `only_users` 里的用户提取时，镜像里也只有这些用户的观念。
- **回滚**：`0007` 删表之后，0.7 的镜像既过不了 `migrate`（不认识这条 migration），也跑不了 `serve`（表没了）。出了问题只能往前修，或者把 `SWEEP_DISABLED=1` 设上让它不再读 engine、不再调模型（profile 的写入照常，配了 `LLM_*` 时候选请求仍会往判官队列里排）。要留旧自述或旧镜像，升级之前自己导出。
- **下游部署要做的**：换上 0.8.0 的镜像，设 `ENGINE_VIEWS_SECRET`，改写自己的 `pothos.toml`（八个权重，`[judge] language`），撤掉展示自述的界面与对 `/v1/autobio` 的调用，清掉不再读的环境变量。

## 6. 测试

- **engine client**：观念流的游标、头与解析；`level: null`；没有密钥时不发请求；404 与 403 是可跳过的状态。
- **观念镜像**：插入；有变化才动 `recorded_at`；`statement` 或 `category` 变了清掉归类，只变 `level` 不清；墓碑里的 id 不写；页与游标同事务；翻页与失败时游标的位置。
- **每日重读**：到期从 epoch 读起；读完才记时间；中途失败下一轮仍从头；没变的行不动 `recorded_at`；0 关闭。
- **记忆归类**：§4.4 的表逐行；没有标签与未知标签不用。
- **话题归类**：只取池内用户的可用观念，`active: false` 的不取；关闭的类别不取；`low` 的不取，升到 `mid` 之后才取；写入时主人已不在池内则丢弃；提示词带上类别与整份词表；超长与超量的标签被裁掉而这一条仍然落库；缺失与重复的 `i` 留到下一轮；被拒绝或读不出来的一批逐条重发，单条仍被拒绝或读不出来的记为没有话题，下一批照做；逐条重发没有一条读得出来时什么都不记、这一轮停止；连不上时这一轮停止。
- **一轮 sweep**：步骤的次序；镜像的一步失败不拦后面的；墓碑的一步失败时不调模型。
- **打分**：每类的重合系数；有一边为空是 0；权重为 0 的类别不计也不出现在 `shared_concepts`；分数落在 [0, 1]；没有任何话题时只剩地理。
- **硬筛**：性别与年龄双向；观念不剔除任何人。
- **候选路由**：响应形状；`no_views_yet` 时仍有候选；入队条件（双方都有可用观念）。
- **判官**：输入的分组与次序；每个 domain 的条数上限；处境与健康的旧标签不出现；版本号在可用观念新增或变化、可用记忆新增时变化，在新增低档观念时不变；`active: false` 的一方不入队、不发调用、不写成绩。
- **删除**：`view` 与 `memory` 墓碑各自的效果；够档的观念或可用记忆被删清 verdict；观念从 `mid` 降到 `low` 当即清 verdict，之后这条低档观念被删不再清；一直是低档的观念被顶掉不清；用户级墓碑；离开池子清掉归类记录而留下镜像。
- **migration**：在装着 v0.7 各类数据的库上跑 `0007`，旧表与旧视图消失，`match_profiles` 与 `memory_mirror` 原样。
- **配置**：缺一个权重拒绝启动；`ENGINE_VIEWS_SECRET` 单独出现拒绝启动；仍设着旧变量照常启动。

## 7. 不在本稿

用户自填的硬条件与社会信息；按用户的同意开关某一类观念；识别互补或立场相反的打分；高档与中档分权重；跨类别的话题重合；记忆去重；把一方的观念展示给另一方。

## 8. 留给施工者

三份提示词的具体措辞（§4.6、§4.8 列的要点必须都在）；索引的取舍；每日重读的状态怎么读写；模块怎么拆、文件怎么命名；`recorded_at` 的比较在 SQL 里怎么写；README 各节的组织。

## 9. 本稿依赖 engine v3.3 的几处

1. `GET /svc/v1/views/changes` 的字段、游标参数名（`since`、`after_id`）、页大小上限 1000；没有 `VIEWS_EXPORT_SECRET` 时，没有主密钥答 404，有主密钥答 403。
2. `GET /svc/v1/rows/deletions` 仍认 `x-insights-export-secret`，种类只剩 `memory` 与 `view`；观念被本人删除、被顶掉、被合并时都写 `view` 墓碑。
3. 没有 `[tasks.view_extraction]` 时 `level` 是 `null`。
4. 扫描写入的 `metadata.domain` 是归一后的六个名字之一；新写入的 `circumstance` 与 `health` 是私有的，不进记忆流。
5. `0105` 为搬走与删除的旧行写了 `memory` 墓碑。
6. `GET /svc/v1/insights/deletions` 没有变化。
7. `GET /svc/v1/insights/changes` 与 `GET /svc/v1/facts/changes` 已删除（答 404），账本与画像的表在 migration `0107` 里删掉。
