// 充值弹窗状态 + Rust 命令封装 + 深链回跳处理。
//
// 纪律:
// - 前端只持有额度快照与订单号;access token / sandbox token 与一次性登录
//   票据一律只存在于 Rust 侧(见 src-tauri/src/recharge.rs);
// - 弹窗由 App.vue 统一渲染,设置页只调用 openRecharge() 打开,避免多层传 props;
// - 深链参数先经 parseRechargeReturn 白名单校验，同一订单只在刷新成功后去重,
//   失败允许重试。
import { ref } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { getCurrent, onOpenUrl } from "@tauri-apps/plugin-deep-link";
import { parseRechargeReturn } from "../services/rechargeLink";

/**
 * 充值入口开关（0.1.16）：生产支付尚未上线，设置页入口先隐藏。
 * 支付后端、正式地址与真实验收完成后再改回 true。
 *
 * App.vue 同时用该开关门控深链监听与弹窗渲染：为 false 时不绑定
 * `bindRechargeReturn`、不渲染 `RechargeModal`，外部 `qidiwork://recharge/return`
 * 回跳被静默忽略，不会调用 `recharge_refresh`；改回 true 即恢复原行为。
 * 下方的解析/去重纯函数与回跳处理逻辑本身不依赖开关，保留以便恢复。
 */
export const RECHARGE_ENTRY_ENABLED = false;

/** 后端钱包快照(字段与 Rust `WalletInfo` 一致)。 */
export interface RechargeWallet {
  user_id: string;
  usage_credits: number;
  project_credits: number;
  version: number;
  updated_at: string;
  /** 是否连接本地沙箱服务(前端据此显示「模拟支付」提示)。 */
  sandbox: boolean;
}

/** 去充值的返回体(不含一次性票据)。 */
export interface RechargeCheckout {
  opened: boolean;
  expires_at: string;
}

// ------------------------------------------------------------ 弹窗状态 --

export const rechargeOpen = ref(false);
export const rechargeSeed = ref<RechargeWallet | null>(null);

export function openRecharge(seed: RechargeWallet | null = null): void {
  rechargeSeed.value = seed;
  rechargeOpen.value = true;
}

export function closeRecharge(): void {
  rechargeOpen.value = false;
  rechargeSeed.value = null;
}

// ------------------------------------------------------------ 命令封装 --

export async function fetchRechargeWallet(): Promise<RechargeWallet> {
  return invoke<RechargeWallet>("recharge_wallet");
}

/** 刷新额度。Tauri 命令参数用 camelCase(orderId ↔ Rust `order_id`)。 */
export async function refreshRechargeWallet(orderId?: string): Promise<RechargeWallet> {
  return invoke<RechargeWallet>("recharge_refresh", orderId ? { orderId } : {});
}

export async function startRechargeCheckout(): Promise<RechargeCheckout> {
  return invoke<RechargeCheckout>("recharge_checkout");
}

// ------------------------------------------------------------ 回跳处理 --

/** [`handleRechargeReturn`] 的可注入依赖（App 默认用真实命令与全局弹窗/提示）。 */
export interface RechargeReturnDeps {
  refresh?: (orderId: string) => Promise<RechargeWallet>;
  open?: (wallet: RechargeWallet | null) => void;
  notify?: (message: string) => void;
}

/**
 * 深链回跳的 App 层处理：刷新额度并打开充值弹窗。
 *
 * **失败必须向上抛**：`dispatchReturnUrls` 只有看到 `onReturn` 成功才会把
 * 订单号写入 `handledOrderIds`；如果这里吞掉异常，刷新失败也会被当成已处理，
 * 同一深链再也无法重试。这里先给用户提示，再把原始异常抛回给去重层。
 */
export async function handleRechargeReturn(
  orderId: string,
  deps: RechargeReturnDeps = {},
): Promise<void> {
  const refresh = deps.refresh ?? refreshRechargeWallet;
  const open = deps.open ?? openRecharge;
  const notify = deps.notify ?? (() => {});
  notify(`充值页面已返回(订单 ${orderId}),正在刷新额度…`);
  try {
    const wallet = await refresh(orderId);
    open(wallet);
    notify(
      `额度已刷新:使用量 ${wallet.usage_credits},项目次数 ${wallet.project_credits}。`,
    );
  } catch (e) {
    open(null);
    notify(`充值回跳后刷新额度失败:${String(e)}`);
    // 交回 dispatchReturnUrls：不记为 handled，允许同一深链再次刷新。
    throw e;
  }
}

// ------------------------------------------------------------ 深链回跳 --

interface RechargeReturnHandlers {
  /** 收到合法且未处理过的订单号。 */
  onReturn: (orderId: string) => void | Promise<void>;
  /** 收到形状不合法的深链(缺 order_id/订单号非法/非本应用路径)。 */
  onInvalid?: () => void;
}

/** 已成功处理过的订单号:同一订单的重复回跳(浏览器刷新/重复点「返回」)只刷新一次。 */
export const handledOrderIds = new Set<string>();

/** 正在处理中的订单号:挡住同一批 URL 里重复出现的订单,成功后才转正。 */
const inFlightOrderIds = new Set<string>();

/**
 * 分发深链回跳。
 *
 * 去重语义:
 * - 只有 `onReturn` **成功**后才把订单号记入 `handledOrderIds`;
 * - 失败(命令报错/网络失败)不记入,同一订单的下一次回跳会重新尝试;
 * - 处理中的订单号临时占位,避免同一次事件里重复 URL 并发触发两次刷新。
 */
export function dispatchReturnUrls(
  urls: string[] | null | undefined,
  handlers: RechargeReturnHandlers,
): void {
  for (const raw of urls ?? []) {
    const orderId = parseRechargeReturn(raw);
    if (!orderId) {
      handlers.onInvalid?.();
      continue;
    }
    if (handledOrderIds.has(orderId) || inFlightOrderIds.has(orderId)) continue;
    inFlightOrderIds.add(orderId);
    Promise.resolve()
      .then(() => handlers.onReturn(orderId))
      .then(() => {
        handledOrderIds.add(orderId);
      })
      .catch(() => {
        /* 失败由调用方在会话视图提示;这里只保证订单号不被永久吞掉。 */
      })
      .finally(() => {
        inFlightOrderIds.delete(orderId);
      });
  }
}

/**
 * 订阅 `qidiwork://recharge/return` 回跳,并补查一次冷启动 URL
 * (插件在监听绑定前就可能已发出事件)。
 *
 * @returns 取消订阅函数(组件卸载时调用)。
 */
export async function bindRechargeReturn(
  handlers: RechargeReturnHandlers,
): Promise<() => void> {
  const unlisten = await onOpenUrl((urls) => dispatchReturnUrls(urls, handlers));
  try {
    dispatchReturnUrls(await getCurrent(), handlers);
  } catch {
    /* 非 Tauri 环境/插件不可用:静默降级,充值入口仍可用 */
  }
  return unlisten;
}
