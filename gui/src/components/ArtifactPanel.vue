<script setup lang="ts">
import { ref, watch } from "vue";
import {
  initOffice,
  artifactRef,
  openArtifact,
  revealArtifact,
  removeArtifact,
  deleteArtifact,
  useOfficeState,
  type ArtifactCard,
} from "../composables/useOffice";
import { openPreview, closePreview, previewKey, previewTab } from "../composables/usePreview";
import { pushSystem } from "../composables/useAgent";
import { panelCollapsed, panelWidth, PANEL_MIN, PANEL_MAX } from "../composables/useUiLayout";

const { currentTask, artifacts, taskError } = useOfficeState();
const opening = ref("");
const revealing = ref("");
const removing = ref("");
const deleting = ref("");
const deleteMenuFor = ref("");
const unseen = ref(false);

/** 删除菜单串键防护:同路径不同任务的两张卡片不共用同一菜单 key。 */
function menuKey(card: ArtifactCard): string {
  return `${card.task ?? ""}/${card.path}`;
}

// “查看文件”分流:只有 docx/xlsx/xls/pdf/md 走内部预览 Tab,其余格式
// 交给系统默认程序。markdown 只加进系统打开白名单,不走网页预览。
const previewExtensions = new Set(["docx", "xlsx", "xls", "pdf", "md"]);

watch(() => artifacts.value.length, (count, previous) => {
  if (count > previous && panelCollapsed.value) unseen.value = true;
});
watch(panelCollapsed, (collapsed) => { if (!collapsed) unseen.value = false; });
void initOffice().catch((e) => pushSystem(`办公工作区初始化失败:${String(e)}`));

function canPreview(name: string): boolean {
  const dot = name.lastIndexOf(".");
  return dot >= 0 && previewExtensions.has(name.slice(dot + 1).toLowerCase());
}

async function open(card: ArtifactCard): Promise<void> {
  opening.value = card.path;
  try { await openArtifact(card); }
  catch (e) { pushSystem(`打开文件失败：${String(e)}`); }
  finally { opening.value = ""; }
}

function preview(card: ArtifactCard): void {
  try {
    // 完整引用(含 path+registered_at):同名产物的预览 Tab 互不覆盖
    openPreview(previewTab(artifactRef(card)));
  } catch (e) {
    pushSystem(`无法预览：${String(e)}`);
  }
}

/** 支持的类型进内部预览；其余类型直接用系统默认程序打开。 */
async function view(card: ArtifactCard): Promise<void> {
  if (canPreview(card.name)) preview(card);
  else await open(card);
}

async function openFolder(card: ArtifactCard): Promise<void> {
  revealing.value = card.path;
  try { await revealArtifact(card); }
  catch (e) { pushSystem(`打开文件夹失败：${String(e)}`); }
  finally { revealing.value = ""; }
}

function toggleDeleteMenu(card: ArtifactCard): void {
  const key = menuKey(card);
  deleteMenuFor.value = deleteMenuFor.value === key ? "" : key;
}

/** 卡片对应的预览 Tab key(无完整引用时为 null:旧卡片不参与关 Tab)。 */
function tabKeyOf(card: ArtifactCard): string | null {
  try { return previewKey(artifactRef(card)); } catch { return null; }
}

async function removeFromPanel(card: ArtifactCard): Promise<void> {
  // 命令执行期间用户可能切换任务:对卡片所属任务生效。
  const task = card.task ?? "";
  removing.value = card.path;
  try {
    await removeArtifact(card);
    pushSystem(`已从面板移除「${card.name}」，文件仍保留在磁盘`);
  } catch (e) {
    // 后端可能已写隐藏登记后才失败（如删文件失败），提示保留。
    pushSystem(`移除失败：${String(e)}`);
  } finally {
    // 当前任务未变才关闭该产物的预览 Tab（useOffice 已负责重拉列表）。
    if (currentTask.value === task) { const key = tabKeyOf(card); if (key) closePreview(key); }
    deleteMenuFor.value = "";
    removing.value = "";
  }
}

async function deleteFile(card: ArtifactCard): Promise<void> {
  if (!window.confirm(`确定永久删除「${card.name}」吗？此操作不可恢复。`)) {
    deleteMenuFor.value = "";
    return;
  }
  const task = card.task ?? "";
  deleting.value = card.path;
  try {
    await deleteArtifact(card);
    pushSystem(`已删除「${card.name}」`);
  } catch (e) {
    // 失败也可能已写隐藏登记（删文件失败），错误提示必须保留。
    pushSystem(`删除失败：${String(e)}`);
  } finally {
    // 任务已切换时不关闭新任务里同名文件的预览。
    if (currentTask.value === task) { const key = tabKeyOf(card); if (key) closePreview(key); }
    deleteMenuFor.value = "";
    deleting.value = "";
  }
}

function sizeText(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function fileKind(name: string): string { return name.split(".").pop()?.toUpperCase() ?? "文件"; }

function startResize(e: MouseEvent): void {
  const startX = e.clientX;
  const startW = panelWidth.value;
  const move = (ev: MouseEvent) => { panelWidth.value = Math.min(PANEL_MAX, Math.max(PANEL_MIN, startW - (ev.clientX - startX))); };
  const up = () => { window.removeEventListener("mousemove", move); window.removeEventListener("mouseup", up); };
  window.addEventListener("mousemove", move);
  window.addEventListener("mouseup", up);
  e.preventDefault();
}
</script>

<template>
  <aside v-if="panelCollapsed" class="artifact-rail">
    <button class="rail-expand" title="展开资料与成果" @click="panelCollapsed = false">«</button>
    <button class="rail-text" @click="panelCollapsed = false">资料与成果</button>
    <span v-if="unseen" class="rail-dot" aria-label="有新成果"></span>
  </aside>
  <aside v-else class="artifact-panel" aria-label="资料与成果">
    <div class="resize-handle" @mousedown="startResize"></div>
    <div class="panel-title">资料与成果<button class="collapse-btn" title="折叠资料与成果" @click="panelCollapsed = true">»</button></div>
    <div class="panel-body" @click="deleteMenuFor = ''">
      <section class="file-section results-section">
        <div class="section-heading"><h2>成果文件 <span>{{ artifacts.length }}</span></h2></div>
        <p class="section-description">只显示当前任务登记的交付文件</p>
        <div v-if="taskError" class="task-error" role="alert">{{ taskError }}</div>
        <ul v-if="artifacts.length" class="card-list">
          <li v-for="card in artifacts" :key="`${card.name}|${card.path}|${card.registered_at}`" class="card">
            <div class="card-head"><span class="file-type">{{ fileKind(card.name) }}</span><span class="card-name" :title="card.name">{{ card.name }}</span></div>
            <div class="card-meta">{{ sizeText(card.size) }}</div>
            <p v-if="card.note" class="card-note">{{ card.note }}</p>
            <div class="card-actions">
              <button class="act primary" :disabled="!!opening" title="支持预览的格式在应用内查看，其他格式用系统程序打开" @click="view(card)">{{ opening === card.path ? '打开中…' : '查看文件' }}</button>
              <button class="act" :disabled="!!revealing" title="在文件资源管理器中定位文件" @click="openFolder(card)">{{ revealing === card.path ? '定位中…' : '打开文件夹' }}</button>
              <button class="act danger" :disabled="!!removing || !!deleting" @click.stop="toggleDeleteMenu(card)">删除</button>
            </div>
            <div v-if="deleteMenuFor === menuKey(card)" class="delete-options" @click.stop>
              <button :disabled="!!removing" @click="removeFromPanel(card)">{{ removing === card.path ? '移除中…' : '仅从面板移除' }}</button>
              <button class="danger" :disabled="!!deleting" @click="deleteFile(card)">{{ deleting === card.path ? '删除中…' : '删除文件' }}</button>
            </div>
          </li>
        </ul>
        <div v-else class="empty-state"><span class="empty-symbol">▤</span><p>成果会出现在这里</p><small>只展示任务登记的交付文件，<br>不会扫描工作区里的临时文件。</small></div>
      </section>
    </div>
  </aside>
</template>

<style scoped>
.artifact-panel { background: var(--bg-panel); border-left: 1px solid var(--border); display: flex; flex-direction: column; min-height: 0; min-width: 0; position: relative; }
.artifact-rail { background: var(--bg-panel); border-left: 1px solid var(--border); display: flex; flex-direction: column; align-items: center; padding-top: 12px; gap: 12px; }
.rail-expand, .rail-text { border: 0; background: none; color: var(--text-secondary); padding: 2px; }
.rail-text { writing-mode: vertical-rl; font-size: 12px; letter-spacing: .15em; }
.rail-dot { width: 7px; height: 7px; border-radius: 50%; background: var(--accent); }
.resize-handle { position: absolute; left: -3px; top: 0; bottom: 0; width: 7px; cursor: col-resize; z-index: 5; }
.resize-handle:hover { background: var(--accent-soft); }
.panel-title { display: flex; justify-content: space-between; align-items: center; height: 48px; flex-shrink: 0; padding: 12px 18px; font-size: 13px; font-weight: 600; border-bottom: 1px solid var(--border); }
.collapse-btn { border: 0; background: none; color: var(--text-secondary); font-size: 16px; }
.panel-body { flex: 1; overflow-y: auto; padding: 18px 16px; }
.section-heading { display: flex; align-items: center; justify-content: space-between; }
h2 { font-size: 13px; font-weight: 600; margin: 0; }
h2 span { color: var(--text-secondary); margin-left: 6px; font-size: 12px; font-weight: 400; }
.section-description { font-size: 12px; color: var(--text-secondary); margin: 8px 0 16px; overflow-wrap: anywhere; }
.task-error { font-size: 12px; color: var(--danger); background: var(--bg-base); border: 1px solid var(--danger); border-radius: 6px; padding: 8px 10px; margin-bottom: 12px; overflow-wrap: anywhere; }
.results-section { border-top: 0; margin-top: 0; padding-top: 0; }
.card-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 10px; }
.card { border: 1px solid var(--border); border-radius: 9px; padding: 12px; background: var(--bg-panel); }
.card-head { display: flex; align-items: center; gap: 8px; min-width: 0; }
.file-type { flex-shrink: 0; font-size: 10px; font-weight: 600; color: var(--accent); padding: 5px; border: 1px solid var(--accent-soft); border-radius: 4px; }
.card-name { min-width: 0; font-weight: 500; font-size: 13px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.card-meta { margin-top: 8px; font-size: 11px; color: var(--text-secondary); }
.card-note { font-size: 12px; line-height: 1.6; color: var(--text-secondary); overflow-wrap: anywhere; }
.card-actions { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 6px; margin-top: 12px; }
.act { min-width: 0; border: 1px solid var(--border); background: var(--bg-panel); border-radius: 6px; padding: 6px 2px; font-size: 12px; color: var(--text-secondary); }
.act.primary { background: var(--accent); border-color: var(--accent); color: #fff; }
.act.danger { color: var(--danger); }
.act:disabled { opacity: .6; }
.delete-options { margin-top: 8px; border: 1px solid var(--border); border-radius: 6px; overflow: hidden; display: flex; flex-direction: column; }
.delete-options button { border: 0; border-bottom: 1px solid var(--border); background: var(--bg-base); color: var(--text-primary); padding: 8px; font-size: 12px; text-align: left; }
.delete-options button:last-child { border-bottom: 0; }
.delete-options button:hover { background: var(--accent-soft); }
.delete-options button.danger { color: var(--danger); }
.delete-options button:disabled { opacity: .6; }
.empty-state { text-align: center; padding: 20px 10px; background: var(--bg-base); border-radius: 8px; color: var(--text-secondary); }
.empty-symbol { font-size: 23px; color: #9caac0; }
.empty-state p { font-size: 13px; margin: 10px 0 6px; }
.empty-state small { font-size: 12px; line-height: 1.8; }
</style>
