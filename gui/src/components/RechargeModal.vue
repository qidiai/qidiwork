<script setup lang="ts">
// 充值弹窗:展示使用量额度 / 项目次数,刷新,跳转充值网页。
//
// 所有网络与身份处理都在 Rust(recharge.rs):本组件只 invoke 命令并展示
// 脱敏后的额度快照,不接触访问令牌 / 票据 / 沙箱令牌。
import { computed, onMounted, ref } from "vue";
import {
  fetchRechargeWallet,
  refreshRechargeWallet,
  startRechargeCheckout,
  type RechargeWallet,
} from "../composables/useRecharge";

const props = defineProps<{ initial?: RechargeWallet | null }>();
const emit = defineEmits<{ close: [] }>();

const wallet = ref<RechargeWallet | null>(props.initial ?? null);
const loading = ref(false);
const error = ref("");
const checkoutBusy = ref(false);
const checkoutMessage = ref("");
const checkoutError = ref("");

const hasWallet = computed(() => wallet.value !== null);
const usageCredits = computed(() => wallet.value?.usage_credits ?? 0);
const projectCredits = computed(() => wallet.value?.project_credits ?? 0);
const accountId = computed(() => wallet.value?.user_id || "—");
const updatedAt = computed(() => fmtTime(wallet.value?.updated_at ?? ""));

function fmt(n: number): string {
  return Number.isFinite(n) ? n.toLocaleString("zh-CN") : "—";
}

function fmtTime(raw: string): string {
  if (!raw) return "—";
  const parsed = new Date(raw);
  return Number.isNaN(parsed.getTime()) ? raw : parsed.toLocaleString("zh-CN");
}

async function load(): Promise<void> {
  loading.value = true;
  error.value = "";
  try {
    wallet.value = await fetchRechargeWallet();
  } catch (e) {
    error.value = String(e);
  } finally {
    loading.value = false;
  }
}

async function refresh(): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  error.value = "";
  try {
    wallet.value = await refreshRechargeWallet();
  } catch (e) {
    error.value = String(e);
  } finally {
    loading.value = false;
  }
}

async function checkout(): Promise<void> {
  if (checkoutBusy.value) return;
  checkoutBusy.value = true;
  checkoutError.value = "";
  checkoutMessage.value = "";
  try {
    const res = await startRechargeCheckout();
    if (!res.opened) {
      checkoutError.value = "未能打开充值网页,请重试。";
      return;
    }
    checkoutMessage.value = res.expires_at
      ? `已打开充值网页,票据有效期至 ${fmtTime(res.expires_at)}。完成支付后回到此处点「刷新」。`
      : "已打开充值网页。完成支付后回到此处点「刷新」。";
  } catch (e) {
    checkoutError.value = String(e);
  } finally {
    checkoutBusy.value = false;
  }
}

onMounted(() => {
  if (!wallet.value) void load();
});
</script>

<template>
  <div class="modal-mask" @click.self="emit('close')">
    <div class="modal">
      <div class="modal-head">
        <span class="modal-title">充值 / 额度</span>
        <button class="modal-close" aria-label="关闭" @click="emit('close')">✕</button>
      </div>

      <div class="modal-body">
        <p v-if="wallet?.sandbox" class="sandbox-hint">
          当前连接本地沙箱服务:充值走模拟支付,不会产生真实扣款。
        </p>

        <!-- 首次加载失败:整块错误态 + 重试 -->
        <div v-if="error && !hasWallet" class="error-box">
          <p class="err">{{ error }}</p>
          <button class="btn" :disabled="loading" @click="load">
            {{ loading ? "重试中…" : "重试" }}
          </button>
        </div>

        <template v-else>
          <div v-if="hasWallet" class="credit-grid">
            <div class="credit-cell">
              <span class="credit-num">{{ fmt(usageCredits) }}</span>
              <span class="credit-label">使用量额度</span>
            </div>
            <div class="credit-cell">
              <span class="credit-num">{{ fmt(projectCredits) }}</span>
              <span class="credit-label">项目次数</span>
            </div>
          </div>

          <p v-if="hasWallet" class="meta-line">
            账号 {{ accountId }} · 更新于 {{ updatedAt }}
          </p>
          <p v-if="loading" class="field-hint">正在读取额度…</p>
          <!-- 已有数据时刷新失败:保留旧数据,内联提示 -->
          <p v-if="error && hasWallet" class="err">{{ error }}</p>

          <div class="actions">
            <button class="btn" :disabled="loading" @click="refresh">
              {{ loading ? "刷新中…" : "刷新" }}
            </button>
            <button class="btn primary" :disabled="checkoutBusy" @click="checkout">
              {{ checkoutBusy ? "正在打开…" : "去充值" }}
            </button>
          </div>

          <p v-if="checkoutMessage" class="ok">{{ checkoutMessage }}</p>
          <p v-if="checkoutError" class="err">{{ checkoutError }}</p>

          <p class="field-hint">
            充值网页会使用一次性票据登录,票据只能使用一次;桌面端不会保存或显示它。
          </p>
        </template>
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
  z-index: 105;
}

.modal {
  width: 420px;
  max-width: calc(100vw - 48px);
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
  gap: 12px;
  color: var(--text-primary);
}

.sandbox-hint {
  margin: 0;
  padding: 8px 10px;
  border: 1px dashed var(--warning, #b45309);
  border-radius: var(--radius);
  color: var(--warning, #b45309);
  font-size: var(--font-size-sm);
}

.credit-grid {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 10px;
}

.credit-cell {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding: 12px 14px;
  border: 1px solid var(--border);
  border-radius: var(--radius);
  background: var(--bg-panel);
}

.credit-num {
  font-size: 22px;
  font-variant-numeric: tabular-nums;
  color: var(--text-primary);
}

.credit-label {
  font-size: var(--font-size-sm);
  color: var(--text-disabled);
}

.meta-line {
  margin: 0;
  font-size: var(--font-size-sm);
  color: var(--text-secondary);
  word-break: break-all;
}

.actions {
  display: flex;
  justify-content: flex-end;
  gap: 8px;
}

.btn {
  border: 1px solid var(--border);
  background: var(--bg-panel);
  color: var(--text-primary);
  border-radius: var(--radius);
  padding: 7px 16px;
  font-size: var(--font-size-sm);
  cursor: pointer;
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

.error-box {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 8px;
}

.err {
  color: var(--danger, #c0392b);
  font-size: var(--font-size-sm);
  margin: 0;
  word-break: break-all;
}

.ok {
  color: var(--success);
  font-size: var(--font-size-sm);
  margin: 0;
}

.field-hint {
  font-size: var(--font-size-sm);
  color: var(--text-disabled);
  margin: 0;
}
</style>