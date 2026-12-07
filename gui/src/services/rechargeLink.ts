/**
 * 充值回跳深链解析(纯函数,无任何运行时依赖)。
 *
 * 契约(与 website/qidi-pay 的 buildReturnDeepLink 一致):
 *   qidiwork://recharge/return?order_id=<1-64 位 [A-Za-z0-9_-]>
 *
 * 解析失败一律返回 null:App 只接受自己认识的形状,不把浏览器传来的
 * 任意 URL 当成可信输入。
 */
export const RECHARGE_RETURN_URL = "qidiwork://recharge/return";

/** 订单号白名单:与充值网页、Rust 侧校验保持同一规则。 */
const ORDER_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;

/** 深链最大长度:超过即视为异常输入(正常 URL 远小于此值)。 */
const MAX_LINK_LENGTH = 2048;

export function parseRechargeReturn(raw: string): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > MAX_LINK_LENGTH) return null;

  let url: URL;
  try {
    url = new URL(trimmed);
  } catch {
    return null;
  }

  if (url.protocol !== "qidiwork:") return null;
  if (url.username || url.password) return null;
  // qidiwork://recharge/return → host=recharge, pathname=/return
  if (url.host.toLowerCase() !== "recharge") return null;
  if (url.pathname.replace(/\/+$/, "") !== "/return") return null;

  const orderId = (url.searchParams.get("order_id") ?? "").trim();
  return ORDER_ID_RE.test(orderId) ? orderId : null;
}