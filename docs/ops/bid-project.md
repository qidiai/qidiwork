# 标书项目工作区（bid_project）

## 用途

把「一份标书 = 一个目录」落成工程制品：目录里放一份清单 + 一堆按章拆分的 Markdown，
`bid_project build` 一键合并成 `BidExportRequest` 灌进工程蓝模板，产出可直接交付的 `.docx`，
并立刻跑 24 项结构校验（样式 / 页边距 / 目录 / 章节 / 表格 / 图注 / 暗标元数据等）。
适合多人分章协作（一人一章一个 md）与批量出稿；退出码机器可读，失败会点名不合格的 check。

CLI 位置：`gui/src-tauri/cli/src/bin/bid_project.rs`（crate `qidiwork-cli`，`cargo run -p qidiwork-cli --bin bid_project`）。
默认模板：`gui/src-tauri/resources/templates/bid-engineering-blue-v1.docx`（清单 `style_id` 可换）。
项目管理页数红线与紧凑版式：清单 `max_pages` 或 `build --max-pages` 设上限（超页 exit 3），
`build --compact` 换紧凑模板（1.3 行距 / 1.0cm 边距 / 表字号 10.5pt）压页数。
（只导出单份 md 时仍可用 `bid_export --md`，见 `docs/ops/bid-export-cli.md`。）

## 目录结构

```text
<proj>/
  bid.project.json            # 项目清单（书名 / 模板样式 / 图宽 / 章节顺序）
  chapters/
    01-概述.md                # new 时自动生成，含 2 个示例小节
    02-施工部署.md            # 自己加；默认按文件名升序合并
  assets/
    image3.png                # 章节里 ![图注](assets/image3.png) 引用
  out.docx                    # build 默认输出（可用 -o 改）
```

`bid.project.json`：

```json
{
  "project_id": "ah-2026-gaobiao-001",
  "title": "某县2026年度高标准农田建设项目施工组织设计",
  "client": "某县农业农村局",
  "bid_deadline": "2026-12-20",
  "style_id": null,
  "figure_width_cm": null,
  "max_pages": null,
  "strict_images": false,
  "chapters": []
}
```

- `project_id`：项目唯一标识；资料跨项目授权按它比对，缺省回退到 `title`。
- `client` / `bid_deadline`：只进体检报告，不参与门禁。

- `title`：书名。**各 md 文件自己的 H1 一律忽略**，书名只认这里。
- `chapters` 为 `[]` 或缺省 → 取 `chapters/*.md` **按文件名升序**（推荐 `01-`/`02-` 前缀）；
  显式列成 `["chapters/02-施工部署.md", "chapters/01-概述.md"]` 则**以列表顺序为准**。
- `style_id`：`build` 用它选模板 `gui/src-tauri/resources/templates/<style_id>.docx`；
  `null` / 缺省 → `bid-engineering-blue-v1`（工程蓝）。id 非法或模板不存在 →
  `ERROR 模板解析失败: 模板未找到: <style_id>.docx` exit 2。
- `figure_width_cm`：透传给导出层，`null` 用默认 15.5cm。
- `max_pages`：页数上限（`null` / 缺省 = 不设限）。**优先级：CLI `--max-pages` > 本字段 > 不设限**
  （§7.5）；`build` 摘要恒带 `"max_pages_source":"cli|manifest|none"`，超页 → `PAGES_EXCEEDED` + exit 3。
- `strict_images`：缺图是否硬错误（§7.4）。默认 `false` = **降级**：跳过该图、图注留成段落、
  打 `WARN 缺图: <path>`，`check` 把它列进 `PROJECT FAIL`；写成 `true` = 恢复硬错误
  `ERROR 章节解析失败 …: 图片不存在: <path>` + exit 2。两种情况下 docx 里都**不会**留悬空图片引用。

Markdown 口径与 `bid_export --md` 完全一致（见 P1-1 规格 §1）：`##` 成章、`###`/`####` 成小节、
GFM 表格、整行 `![图注](路径)` 成图（连写 3 行合成三栏图桌、`{wide}` 后缀为通栏图、
`{ai}` 后缀给**该张**图图注追加「（AI 生成示意图）」、`{wide,ai}` 可组合）。图片标记内只认
`wide` / `ai`（大小写敏感），出现其它标记或空标记（`{AI}`、`{width}`、`{wide,}`、`{}`）→
`ERROR 章节解析失败 …: 图片标记不识别: <花括号内原文>` + exit 2，不会静默丢图。
图片相对路径一律按**项目根目录**（`<proj>/`）解析——`assets/` 与 `chapters/` 平级，
所以 `chapters/01-概述.md` 里写 `![施工现场平面布置](assets/image3.png)`，
指向 `<proj>/assets/image3.png`（写成 `chapters/assets/…` 会找不到图）。

## 五个子命令

在工作目录 `gui/src-tauri` 下执行：

```bash
# 1) 建骨架：清单 + chapters/01-概述.md + assets/
bid_project new <dir> --title "某县2026年度高标准农田建设项目施工组织设计"

# 2) 导出：合并所有章节 → docx（默认 <dir>/out.docx）→ 24 项校验
bid_project build <dir> [-o <out.docx>] [--no-number] [--compact] [--max-pages <N>]

# 3) 体检：不导出，只查清单 / 章节文件 / 图片引用 / 结构合法性
bid_project check <dir>

# 4) 标书体检：评分响应 + 废标核对 + 资料授权 → 标书体检报告.md
bid_project report <dir> [-o <report.md>]

# 5) 项目次数：agent/UI 在「完整重写」前显式占用/确认/退回 1 次项目额度
bid_project project-credit <reserve|confirm|release> --request-key <key> [--reservation-id <id>] [--attempt <n>] [--reason full-rewrite]
```

### 项目次数计费

计费口径与 `services/payment-sandbox` 的 `/v1/project-credits/*` 对齐：

- **`new`（新建项目）扣 1 次**：先 `reserve`，骨架创建成功后 `confirm`，
  创建失败 `release`。
- **`project-credit`（完整重写）扣 1 次**：agent/UI 在「完整重写」前显式调用
  `reserve`，完成后 `confirm`，失败 `release`。仓库内暂无独立的「完整重写」
  CLI 流程，本命令只提供可调用入口；调用方须按下面的约定使用。
- **普通修改、`build`、`check`、`report`/导出不扣次。** 这些命令不安装计费门禁。

模式由环境变量 `QIDI_PAYMENT_PROJECT_CREDITS_MODE` 控制：

| 值 | 行为 |
| --- | --- |
| `record`（默认） | 沙箱/离线友好：reserve/confirm 失败只打 `WARN`，创建照常进行 |
| `enforce` | 硬门禁：reserve 失败阻止创建；创建后 confirm 失败返回 `ERROR` |
| `off` | 完全关闭，不请求计费服务 |

身份与服务地址复用充值链路：`QIDI_PAYMENT_API_URL`（默认
`http://127.0.0.1:8088`）、`QIDI_PAYMENT_SANDBOX_TOKEN`。API 基址是本机回环且
sandbox token 非空时使用沙箱身份（Bearer + `X-Mock-User`），否则使用
`auth.json` 里的 QIDI JWT。token 只在 Rust 侧使用，不下发前端、不进日志。

`project-credit` 调用约定：

1. `reserve --request-key <key>`：成功输出一行 JSON（含 `reservation_id`）与
   `CREDIT OK`；reservation id 会缓存在 `%TEMP%/qidiwork-project-credits/`
   （仅 id，无凭据），供后续进程复用。
2. `confirm` / `release --request-key <key>`：默认读取上面的缓存；也可用
   `--reservation-id <id>` 显式指定。`request_key` 长度必须为 8..=128 字符。
3. `--attempt <n>`：显式指定尝试序号，实际发送的 key 为 `<key>:a<n>`
   （超过 128 字符时退化为 `new:<sha256>`）。
4. `--reason full-rewrite` 只作为调用意图标记回显在摘要里，方便审计。

`new` 的幂等键由 CLI 自动生成：`<规范化项目绝对路径>:new`（Windows 转小写；
超长时退化为 `new:<sha256>`）。

**失败重试（attempt）**：payment-sandbox 对同一 `request_key` 的 reservation 是
终态幂等——一旦 `release`，再次 `reserve` 只返回原记录、不会重新扣次。为避免
「创建失败 → release → 修复后重试」卡死：

- `new` 与 `project-credit reserve` 遇到 `released` 终态时会**自动**派生
  `<key>:a<时间戳+进程号>` 重新 `reserve`，随后正常 `confirm`；
- 也可由调用方用 `--attempt <n>` 显式指定序号（`<key>:a<n>`）；
- 净扣次仍为 1 次：已 released 的记录不再扣次，只有新 attempt 的 reservation
  被 confirm。

- `build` 默认自动编号：合并完成后**统一重号**（`第N章` / `N.M` / `N.M.K`），
  各文件不再各自从「第一章」重来；已显式编号的标题原样保留。
  `--no-number` 关掉自动编号（标题按作者原样保留）。
- `build` 成功后先打一行 JSON 摘要、再打 `BUILD OK`；
  结构校验不合格打印 `BUILD FAIL <失败 check 名,逗号分隔>` 并 exit 1；
  参数 / 清单 / 章节解析 / 导出错误打印 `ERROR <原因>` 并 exit 2。
- `build --compact`：模板改取 `<style_id>-compact.docx`（默认 `bid-engineering-blue-v1-compact.docx`，
  随仓库提交，由 `gen_bid_template --compact` 生成），版式 1.3 行距 / 1.0cm 边距 / 表字号 10.5pt；
  24 项 check 的数量与名称不变，版式类期望值按压缩档位计算。模板缺失 →
  `ERROR 紧凑模板缺失（先运行 gen_bid_template --compact）` exit 2。
- `build --max-pages <N>`：页数红线，优先于清单 `max_pages`；**只有设了上限时才**用本机 WPS
  实测页数（§7.6，无上限不测、摘要不含 `pages`）。实测 `pages > N` → 摘要后打印
  `PAGES_EXCEEDED pages=<n> max=<N>` 并 exit 3（**docx 保留**，便于人工删减后重跑）；
  测量失败只打 `WARN`，不改退出码。
- 摘要字段：`path` / `bytes` / `chapters` / `paragraphs` / `tables` / `figures` 恒有，
  `max_pages_source`（`cli|manifest|none`）恒有，`pages` 仅在测到页数时出现。
- `check` 健康 → `PROJECT OK` exit 0；有问题 → `PROJECT FAIL <问题,逗号分隔>` exit 1。
- `new` 在已有 `bid.project.json` 的目录上重复执行 → `ERROR 项目已存在` exit 2（不覆盖稿件）。

## 标书体检（`bid_project report`）

项目目录可选放三个文件：

- `bid.scoring.json`：评分项 + 废标项。评分项 `response` 支持 `chapter` / `section` / `keywords`；章节内用 `<!-- 响应: S01 -->` 显式标记，废标项用 `<!-- 废标: D01 -->`。
- `bid.materials.json`：人员、证书、业绩资料库。
- `bid.authorizations.json`：跨项目复用授权记录（`material_id` / `to_project` / `expires_at`）。

硬规则：跨项目复用资料必须在 `bid.authorizations.json` 有有效记录；没有记录 = 待授权 = `REPORT FAIL`。**未得到用户明确授权，不得把资料写入标书。** 同项目自有资料（`source_project` 等于当前项目）不需要额外授权。

`report` 默认输出 `<dir>/标书体检报告.md`，采用原子写（同目录临时文件 +
`sync_all` + rename），不会留下半截报告。退出码：`0` 通过，`1` 有评分缺项 / 未核对废标项 / 待授权资料 / 结构问题，`2` 参数或 JSON 解析错误。

GUI 标书体检弹窗对「已授权」的跨项目资料提供「撤销授权」按钮：确认后向
`bid.authorizations.json` 追加一条带 `revoked_at` 的记录（不删除历史），
该资料立即回到「待授权」，并自动刷新报告。撤销只影响跨项目复用资料，
本项目自有资料没有可撤销记录。

## 完整示例

```bash
cd gui/src-tauri
PROJ="G:/qidicode/target/tmp/bid-p0a/proj-demo"

# 1) 建项目
cargo run -p qidiwork-cli --bin bid_project -- new "$PROJ" --title "某县2026年度高标准农田建设项目施工组织设计"
# {"dir":"…/proj-demo","manifest":"…/proj-demo\bid.project.json"}
# NEW OK

# 2) 写第二章（文件名前缀决定合并顺序；文件里的 H1 会被忽略）
cat > "$PROJ/chapters/02-施工部署.md" <<'EOF'
# 忽略的书名

## 施工部署

先地下后地上，分区分段流水施工。

### 施工顺序

测量放线 → 土方开挖 → 渠系砌筑 → 田间道路。
EOF

# 3) 导出（输出 …/proj-demo/out.docx）
cargo run -p qidiwork-cli --bin bid_project -- build "$PROJ"
# {"path":"…/proj-demo\out.docx","bytes":4899,"chapters":3,"paragraphs":3,"tables":0,"figures":0}
# BUILD OK

# 4) 体检（不产出文件）
cargo run -p qidiwork-cli --bin bid_project -- check "$PROJ"
# PROJECT OK
```

`out.docx` 即可直接用 WPS / Word 打开；样式、页边距、目录域、页眉页脚都来自模板，
正文内容全部由 Markdown 生成。要改模板样式参数属另一条线（P0b `DocStyle`），不在本文范围。

## 排障对照

| 现象 | 原因 | 处理 |
|---|---|---|
| `ERROR 项目清单缺失: bid.project.json` | 目录里没有清单（先 `new`，或路径指错） | 确认 `<dir>/bid.project.json` 存在 |
| `ERROR 项目已存在` | 目标目录已有清单 | 换目录；确需重建先自行备份并删除清单 |
| `ERROR 章节目录为空: chapters/` | 清单 `chapters=[]` 且 `chapters/` 无 `.md` | 往 `chapters/` 放 `01-….md`，或在清单里显式列出 |
| `ERROR 章节文件不存在: …` | 清单里列的文件不在盘上 | 改清单或补文件 |
| `ERROR 章节解析失败 …: 图片不存在: …` | md 引用的图片缺失（相对**项目根目录**解析） | 图片放进 `<proj>/assets/`，md 写 `assets/xxx.png` |
| `ERROR 模板解析失败: 模板未找到: …` | 清单 `style_id` 指向的模板不存在 / id 非法 | 改成 `null` 用默认工程蓝，或把 `<style_id>.docx` 放进 `resources/templates/` |
| `ERROR 章节解析失败 …: 表格第 N 行列数不符` | GFM 表格列数不一致 | 补齐竖线单元格（每行列数一致） |
| `PROJECT FAIL 至少需要一章` | 所有 md 都没有 `##` 小节 | 章文件里至少一个 `##` |
| `PROJECT FAIL 图注不能为空` | 图片行 `![…]()` 图注为空且单图无组图注 | 给图注补字 |
| `ERROR 紧凑模板缺失（先运行 gen_bid_template --compact）` | 用了 `--compact` 但仓库/安装目录缺 `bid-engineering-blue-v1-compact.docx` | 在 `gui/src-tauri` 跑 `cargo run -p qidiwork-cli --bin gen_bid_template -- --compact` |
| `PAGES_EXCEEDED pages=75 max=50` | 实测页数超上限（exit 3，docx 已保留） | 先试 `--compact`，仍超则人工删减内容（压缩只改版式，不删字） |
| `WARN 缺图: assets/x.png` | `strict_images=false` 时缺图降级（跳过该图、图注留段落） | 补图，或在清单写 `"strict_images": true` 改成硬错误提前拦住 |
| `BUILD FAIL <check 名>` | docx 结构校验不过（模板/样式被改） | 用 `bid_export --check-only out.docx`（紧凑产物加 `--compact`）复现，核对模板未被篡改 |
