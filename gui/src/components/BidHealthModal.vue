<script setup lang="ts">
// 标书体检(P1):评分响应 + 废标核对 + 资料授权 + 结构问题。
// 后端入口 `bid_health_report` / `bid_health_authorize`；报告落项目目录。
import { computed, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { pushSystem } from "../composables/useAgent";

const emit = defineEmits<{ close: [] }>();

type ScoringRow = {
  id: string;
  category: string;
  title: string;
  max_score: number;
  chapter: string;
  section: string;
  status: string;
  detail: string;
};
type ScoringReport = {
  configured: boolean;
  total: number;
  responded: number;
  partial: number;
  missing: number;
  items: ScoringRow[];
};
type DisqualificationRow = { id: string; title: string; status: string; detail: string };
type DisqualificationReport = { total: number; checked: number; missing: number; items: DisqualificationRow[] };
type MaterialRow = {
  id: string;
  name: string;
  kind: string;
  source_project: string;
  used_in: string[];
  status: string;
  detail: string;
};
type MaterialsReport = {
  total: number;
  authorized: number;
  pending: number;
  missing: number;
  items: MaterialRow[];
};
type HealthReport = {
  project: { id: string; title: string; client: string; bid_deadline: string };
  scoring: ScoringReport;
  disqualification: DisqualificationReport;
  materials: MaterialsReport;
  structure: { ok: boolean; problems: string[] };
  ok: boolean;
  generated_at: string;
};
type BidHealthResult = {
  report: HealthReport;
  report_path: string;
  report_markdown: string;
};

const projectDir = ref("");
const busy = ref(false);
const error = ref("");
const result = ref<BidHealthResult | null>(null);
/** 报告绑定的项目目录：结果只对这份目录有效（切换目录必须清空旧报告）。 */
const resultDir = ref("");

const authorizingId = ref("");
const authBy = ref("");
const authScope = ref("仅用于本项目投标文件");
const authExpires = ref("");
const revokingId = ref("");

// 报告与项目目录强绑定：手工改路径/重新选择目录后，旧报告（含其资料 ID 与
// 授权状态）立即作废，防止"用 A 项目的报告去授权 B 项目"（体检 P0-4）。
watch(projectDir, (next) => {
  if (next.trim() === resultDir.value) return;
  result.value = null;
  resultDir.value = "";
  authorizingId.value = "";
  revokingId.value = "";
  error.value = "";
});

const canRun = computed(() => !busy.value && projectDir.value.trim().length > 0);
const pendingMaterials = computed(
  () => result.value?.report.materials.items.filter((m) => m.status === "pending_authorization") ?? [],
);
const authorizing = computed(
  () => pendingMaterials.value.find((m) => m.id === authorizingId.value) ?? null,
);

function scoringStatus(s: string): string {
  if (s === "responded") return "已响应";
  if (s === "partial") return "部分响应";
  return "缺项";
}

function materialStatus(s: string): string {
  if (s === "authorized") return "已授权";
  if (s === "missing") return "资料缺失";
  return "待授权";
}

/** 是否为「跨项目复用」资料（本项目自有资料不需要、也不能撤销跨项目授权）。 */
function isCrossProject(sourceProject: string): boolean {
  const current = result.value?.report.project.id ?? "";
  const source = sourceProject.trim();
  return source.length > 0 && source !== current;
}

function statusClass(s: string): string {
  if (s === "responded" || s === "authorized" || s === "checked") return "ok";
  if (s === "partial") return "warn";
  return "bad";
}

async function pickDir(): Promise<void> {
  error.value = "";
  try {
    const { open } = await import("@tauri-apps/plugin-dialog");
    const picked = await open({
      multiple: false,
      directory: true,
      title: "选择标书项目目录（含 bid.project.json）",
    });
    if (typeof picked === "string" && picked) projectDir.value = picked;
  } catch (e) {
    error.value = `选择目录失败：${String(e)}`;
  }
}

async function runReport(notify = true): Promise<void> {
  if (!canRun.value) return;
  const dir = projectDir.value.trim();
  busy.value = true;
  error.value = "";
  try {
    const res = await invoke<BidHealthResult>("bid_health_report", {
      projectDir: dir,
    });
    // 期间用户改了目录：丢弃这份结果，不覆盖新目录的视图。
    if (projectDir.value.trim() !== dir) return;
    result.value = res;
    resultDir.value = dir;
    authorizingId.value = "";
    revokingId.value = "";
    if (notify) {
      pushSystem(res.report.ok ? "标书体检通过" : "标书体检未通过，请查看体检报告");
    }
  } catch (e) {
    error.value = String(e);
  } finally {
    busy.value = false;
  }
}

async function openReport(): Promise<void> {
  if (!result.value) return;
  try {
    await invoke("open_bid_report", {
      projectDir: projectDir.value.trim(),
      reportPath: result.value.report_path,
    });
  } catch (e) {
    error.value = `打开报告失败：${String(e)}`;
  }
}

async function authorize(): Promise<void> {
  const m = authorizing.value;
  if (!m) return;
  if (!authBy.value.trim()) {
    error.value = "请填写授权人";
    return;
  }
  // 授权必须落在"产生这份报告"的项目目录上：目录已切换则强制重新体检。
  const dir = resultDir.value;
  if (!dir || dir !== projectDir.value.trim()) {
    error.value = "项目目录已变更，请重新运行体检后再授权";
    result.value = null;
    resultDir.value = "";
    authorizingId.value = "";
    return;
  }
  busy.value = true;
  error.value = "";
  try {
    // 后端会按磁盘当前状态复核该资料仍为"待授权"，陈旧报告无法越权授权。
    await invoke("bid_health_authorize", {
      projectDir: dir,
      materialId: m.id,
      authorizedBy: authBy.value.trim(),
      scope: authScope.value.trim(),
      expiresAt: authExpires.value || null,
    });
    pushSystem(`已记录 ${m.id} 的跨项目复用授权`);
    authorizingId.value = "";
    busy.value = false;
    await runReport(false);
  } catch (e) {
    error.value = String(e);
    busy.value = false;
  }
}

/** 撤销一次已生效的跨项目资料授权；追加撤销记录后刷新体检报告。 */
async function revoke(row: MaterialRow): Promise<void> {
  const dir = resultDir.value;
  if (!dir || dir !== projectDir.value.trim()) {
    error.value = "项目目录已变更，请重新运行体检后再撤销";
    result.value = null;
    resultDir.value = "";
    return;
  }
  const ok = window.confirm(
    `确认撤销 ${row.id}（${row.name || "未命名"}）的跨项目复用授权？\n撤销后该资料将重新变为「待授权」，需要重新授权才能写入标书。`,
  );
  if (!ok) return;
  busy.value = true;
  error.value = "";
  revokingId.value = row.id;
  try {
    // 后端会按磁盘当前状态复核该资料确实已授权，陈旧报告无法越权撤销。
    await invoke("bid_health_revoke_authorization", {
      projectDir: dir,
      materialId: row.id,
    });
    pushSystem(`已撤销 ${row.id} 的跨项目复用授权`);
    revokingId.value = "";
    busy.value = false;
    await runReport(false);
  } catch (e) {
    error.value = String(e);
    revokingId.value = "";
    busy.value = false;
  }
}
</script>

<template>
  <div class="modal-mask" @click.self="emit('close')">
    <div class="modal">
      <div class="modal-head">
        <span class="modal-title">标书体检</span>
        <button class="modal-close" @click="emit('close')">✕</button>
      </div>

      <div class="modal-body">
        <label class="field">
          <span class="field-label">项目目录</span>
          <div class="path-row">
            <input
              v-model="projectDir"
              class="input"
              placeholder="D:\项目\某县高标准农田标书"
              spellcheck="false"
            />
            <button class="btn ghost" :disabled="busy" @click="pickDir">选择…</button>
          </div>
          <span class="field-hint">目录内需有 bid.project.json；评分项和资料库放 bid.scoring.json / bid.materials.json。项目目录必须是本地绝对路径（不支持相对路径/UNC，不能是符号链接/junction）。</span>
        </label>

        <div class="actions">
          <button class="btn primary" :disabled="!canRun" @click="runReport()">
            {{ busy ? "体检中…" : "运行体检" }}
          </button>
        </div>

        <p v-if="error" class="err">{{ error }}</p>

        <div v-if="result" class="result">
          <div class="verdict" :class="result.report.ok ? 'ok' : 'bad'">
            总体结论：{{ result.report.ok ? "通过" : "不通过" }}
          </div>

          <div class="cards">
            <div class="card"><span class="num">{{ result.report.scoring.missing }}</span><span class="lbl">评分缺项</span></div>
            <div class="card"><span class="num">{{ result.report.scoring.partial }}</span><span class="lbl">部分响应</span></div>
            <div class="card"><span class="num">{{ result.report.disqualification.missing }}</span><span class="lbl">废标未核对</span></div>
            <div class="card"><span class="num">{{ result.report.materials.pending }}</span><span class="lbl">待授权资料</span></div>
            <div class="card"><span class="num">{{ result.report.structure.problems.length }}</span><span class="lbl">结构问题</span></div>
          </div>

          <h3>评分响应矩阵</h3>
          <p v-if="!result.report.scoring.configured" class="hint">未配置 bid.scoring.json，本项跳过。</p>
          <table v-else class="tbl">
            <thead><tr><th>编号</th><th>评分项</th><th>分值</th><th>状态</th><th>说明</th></tr></thead>
            <tbody>
              <tr v-for="row in result.report.scoring.items" :key="row.id">
                <td>{{ row.id }}</td>
                <td>{{ row.title }}</td>
                <td class="right">{{ row.max_score || "—" }}</td>
                <td><span class="badge" :class="statusClass(row.status)">{{ scoringStatus(row.status) }}</span></td>
                <td class="detail">{{ row.detail }}</td>
              </tr>
            </tbody>
          </table>

          <h3>废标项核对</h3>
          <p v-if="result.report.disqualification.total === 0" class="hint">未配置废标项。</p>
          <table v-else class="tbl">
            <thead><tr><th>编号</th><th>条款</th><th>状态</th><th>说明</th></tr></thead>
            <tbody>
              <tr v-for="row in result.report.disqualification.items" :key="row.id">
                <td>{{ row.id }}</td>
                <td>{{ row.title }}</td>
                <td><span class="badge" :class="statusClass(row.status)">{{ row.status === "checked" ? "已核对" : "未核对" }}</span></td>
                <td class="detail">{{ row.detail }}</td>
              </tr>
            </tbody>
          </table>

          <h3>资料引用与授权</h3>
          <p v-if="result.report.materials.total === 0" class="hint">未发现资料引用。</p>
          <table v-else class="tbl">
            <thead><tr><th>资料</th><th>类型</th><th>来源项目</th><th>状态</th><th></th></tr></thead>
            <tbody>
              <tr v-for="row in result.report.materials.items" :key="row.id">
                <td>{{ row.id }}<span v-if="row.name">（{{ row.name }}）</span></td>
                <td>{{ row.kind || "—" }}</td>
                <td>{{ row.source_project || "—" }}</td>
                <td><span class="badge" :class="statusClass(row.status)">{{ materialStatus(row.status) }}</span></td>
                <td class="right">
                  <button
                    v-if="row.status === 'pending_authorization'"
                    class="btn tiny"
                    :disabled="busy"
                    @click="authorizingId = row.id"
                  >
                    授权…
                  </button>
                  <button
                    v-else-if="row.status === 'authorized' && isCrossProject(row.source_project)"
                    class="btn tiny ghost"
                    :disabled="busy || revokingId === row.id"
                    @click="revoke(row)"
                  >
                    {{ revokingId === row.id ? "撤销中…" : "撤销授权" }}
                  </button>
                </td>
              </tr>
            </tbody>
          </table>

          <div v-if="authorizing" class="auth-box">
            <div class="auth-title">授权复用 {{ authorizing.id }}（{{ authorizing.name || "未命名" }}）</div>
            <p class="auth-hint">来源项目：{{ authorizing.source_project || "未填写" }}。确认后写入 bid.authorizations.json，报告会重新体检。</p>
            <input v-model="authBy" class="input" placeholder="授权人姓名（必填）" />
            <input v-model="authScope" class="input" placeholder="授权范围" />
            <input v-model="authExpires" class="input" type="date" />
            <div class="auth-actions">
              <button class="btn primary" :disabled="busy" @click="authorize">确认授权</button>
              <button class="btn ghost" :disabled="busy" @click="authorizingId = ''">取消</button>
            </div>
          </div>

          <h3>结构问题</h3>
          <p v-if="result.report.structure.ok" class="hint">结构校验通过。</p>
          <ul v-else class="problems">
            <li v-for="p in result.report.structure.problems" :key="p">{{ p }}</li>
          </ul>

          <div class="report-row">
            <span class="report-path">报告：{{ result.report_path }}</span>
            <button class="btn ghost" @click="openReport">打开报告</button>
          </div>
        </div>
      </div>

      <div class="modal-foot">
        <button class="btn ghost" @click="emit('close')">关闭</button>
      </div>
    </div>
  </div>
</template>

<style scoped>
.modal-mask {
  position: fixed;
  inset: 0;
  background: rgba(0, 0, 0, 0.4);
  display: flex;
  align-items: center;
  justify-content: center;
  z-index: 100;
}

.modal {
  width: 760px;
  max-width: calc(100vw - 48px);
  max-height: calc(100vh - 64px);
  background: var(--bg-base);
  border: 1px solid var(--border);
  border-radius: 12px;
  box-shadow: 0 8px 32px rgba(0, 0, 0, 0.35);
  display: flex;
  flex-direction: column;
}

.modal-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 14px 18px;
  border-bottom: 1px solid var(--border);
}

.modal-title {
  font-weight: 600;
  color: var(--text-primary);
}

.modal-close {
  background: none;
  border: none;
  color: var(--text-secondary);
  cursor: pointer;
  font-size: 14px;
}

.modal-body {
  padding: 16px 18px;
  display: flex;
  flex-direction: column;
  gap: 14px;
  overflow: auto;
  color: var(--text-primary);
}

.field {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.field-label {
  font-size: var(--font-size-sm);
  color: var(--text-secondary);
  font-weight: 600;
}

.field-hint,
.hint {
  font-size: var(--font-size-sm);
  color: var(--text-disabled);
}

.input {
  flex: 1;
  min-width: 0;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  padding: 8px 10px;
  background: var(--bg-panel);
  color: var(--text-primary);
  font-size: var(--font-size-sm);
}

.path-row {
  display: flex;
  gap: 8px;
  align-items: center;
}

.actions {
  display: flex;
  justify-content: flex-end;
}

.err {
  color: var(--danger, #c0392b);
  font-size: var(--font-size-sm);
  margin: 0;
  word-break: break-all;
}

.result {
  display: flex;
  flex-direction: column;
  gap: 10px;
}

.verdict {
  padding: 8px 12px;
  border-radius: var(--radius);
  font-weight: 600;
}

.verdict.ok {
  background: rgba(46, 160, 67, 0.16);
  color: var(--success);
}

.verdict.bad {
  background: rgba(192, 57, 43, 0.14);
  color: var(--danger, #c0392b);
}

.cards {
  display: grid;
  grid-template-columns: repeat(5, 1fr);
  gap: 8px;
}

.card {
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: 2px;
  padding: 8px;
  border: 1px solid var(--border);
  border-radius: var(--radius);
}

.num {
  font-weight: 600;
  font-size: 18px;
}

.lbl {
  font-size: var(--font-size-sm);
  color: var(--text-disabled);
}

h3 {
  margin: 8px 0 0;
  font-size: var(--font-size-sm);
  color: var(--text-secondary);
}

.tbl {
  width: 100%;
  border-collapse: collapse;
  font-size: var(--font-size-sm);
}

.tbl th,
.tbl td {
  border: 1px solid var(--border);
  padding: 6px 8px;
  text-align: left;
  vertical-align: top;
}

.tbl th {
  color: var(--text-secondary);
  font-weight: 600;
}

.tbl .right {
  text-align: right;
}

.detail {
  color: var(--text-secondary);
}

.badge {
  display: inline-block;
  padding: 1px 6px;
  border-radius: 999px;
  font-size: 12px;
  white-space: nowrap;
}

.badge.ok {
  background: rgba(46, 160, 67, 0.16);
  color: var(--success);
}

.badge.warn {
  background: rgba(214, 137, 16, 0.16);
  color: #b9770e;
}

.badge.bad {
  background: rgba(192, 57, 43, 0.14);
  color: var(--danger, #c0392b);
}

.auth-box {
  display: flex;
  flex-direction: column;
  gap: 8px;
  padding: 10px 12px;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--bg-panel);
}

.auth-title {
  font-weight: 600;
}

.auth-hint {
  margin: 0;
  font-size: var(--font-size-sm);
  color: var(--text-secondary);
}

.auth-actions {
  display: flex;
  gap: 8px;
  justify-content: flex-end;
}

.problems {
  margin: 0;
  padding-left: 18px;
  font-size: var(--font-size-sm);
  color: var(--danger, #c0392b);
}

.report-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  border-top: 1px solid var(--border);
  padding-top: 8px;
}

.report-path {
  font-size: var(--font-size-sm);
  color: var(--text-secondary);
  word-break: break-all;
}

.modal-foot {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
  padding: 12px 18px;
  border-top: 1px solid var(--border);
}

.btn {
  border: 1px solid var(--border);
  background: var(--bg-panel);
  color: var(--text-primary);
  border-radius: var(--radius);
  padding: 7px 16px;
  font-size: var(--font-size-sm);
  cursor: pointer;
  white-space: nowrap;
}

.btn.tiny {
  padding: 3px 10px;
}

.btn:hover:not(:disabled) {
  background: var(--bg-hover);
}

.btn:disabled {
  cursor: not-allowed;
  opacity: 0.6;
}

.btn.primary {
  background: var(--accent);
  border-color: var(--accent);
  color: #fff;
}

.btn.primary:hover:not(:disabled) {
  filter: brightness(1.1);
}

.btn.ghost {
  background: transparent;
}
</style>
