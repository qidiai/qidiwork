import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

// 静态契约 + 行为契约测试：直接加载线上同款 api.js / pay.js，用最小 DOM 桩驱动页面控制器。
const root = path.dirname(fileURLToPath(import.meta.url));
const read = file => fs.readFileSync(path.join(root, file), 'utf8');

const apiSource = read('assets/api.js');
const paySource = read('assets/pay.js');
const siteSources = { ...Object.fromEntries(['assets/api.js', 'assets/pay.js', 'assets/pay.css'].map(f => [f, read(f)])), ...Object.fromEntries(['index.html', 'login/index.html', 'success/index.html'].map(f => [f, read(f)])) };

const IDS = {
  index: [
    'sessionGate', 'sessionMessage', 'refreshWallet', 'usageCredits', 'projectCredits',
    'walletUpdated', 'walletError', 'packagesSection', 'packagesHint', 'packagesError', 'retryPackages',
    'packages', 'listUsage', 'listProject', 'listCombo', 'orderPanel', 'orderStatus', 'orderNo',
    'orderAmount', 'orderCredits', 'orderMessage', 'orderError', 'mockPay', 'paySuccess', 'payFailure',
    'payExpire', 'refreshOrder', 'newOrder', 'goSuccess'
  ],
  login: ['loginStatus', 'loginSpinner', 'loginError', 'loginHint', 'loginRetry', 'backToApp'],
  success: [
    'successStatus', 'successMessage', 'successError', 'successOrderNo', 'successAmount', 'successCredits',
    'successUsage', 'successProject', 'backToApp', 'retryOrderLoad', 'newOrderLink'
  ]
};

const PAGES = { index: 'index.html', login: 'login/index.html', success: 'success/index.html' };

const WALLET = { usage_credits: 1234567, project_credits: 8, updated_at: '2026-12-07T10:00:00+08:00' };

// 对齐 services/payment-sandbox：{ currency, items }，金额字段 amount_cents，无 kind/badge。
const PACKAGES = {
  currency: 'CNY',
  items: [
    {
      id: 'pk_usage_100k', name: '入门使用量包', description: '适合轻度对话',
      amount_cents: 1900, currency: 'CNY', usage_credits: 100000, project_credits: 0
    },
    { id: 'pk_project_5', name: '项目次数包 5 次', amount_cents: 9900, usage_credits: 0, project_credits: 5 },
    { id: 'pk_combo_300k_3', name: '组合包 300k + 3 次', amount_cents: 19900, usage_credits: 300000, project_credits: 3 }
  ]
};

// 创建订单返回 { order, created }；订单详情返回扁平 OrderModel。
function orderPayload(status, overrides = {}) {
  return {
    order: {
      id: 'order_9001', amount_cents: 19900, currency: 'CNY', status,
      package_id: 'pk_combo_300k_3', created_at: '2026-12-07T10:00:00+08:00',
      updated_at: '2026-12-07T10:00:00+08:00', expires_at: '2026-12-07T10:15:00+08:00',
      usage_credits: 300000, project_credits: 3,
      ...overrides
    }
  };
}

function flatOrder(status, overrides = {}) {
  return orderPayload(status, overrides).order;
}

function createElement(tagName) {
  const listeners = new Map();
  const element = {
    tagName: tagName.toUpperCase(),
    children: [],
    attrs: {},
    dataset: {},
    textContent: '',
    className: '',
    hidden: false,
    disabled: false,
    appendChild(child) { this.children.push(child); child.parent = this; return child; },
    replaceChildren(...nodes) { this.children = nodes; for (const node of nodes) node.parent = this; },
    setAttribute(name, value) { this.attrs[name] = String(value); },
    removeAttribute(name) { delete this.attrs[name]; },
    getAttribute(name) { return Object.hasOwn(this.attrs, name) ? this.attrs[name] : null; },
    addEventListener(type, listener) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(listener);
    },
    // 返回第一个监听器的结果，便于 await 异步控制器。
    click() {
      // 与真实 DOM 一致：一次点击触发全部已注册监听器，返回最后一个结果。
      let result;
      for (const handler of listeners.get('click') || []) result = handler({ target: this });
      return result;
    }
  };
  return element;
}

function createSandbox(ids) {
  const nodes = new Map(ids.map(id => {
    const element = createElement('div');
    element.id = id;
    return [id, element];
  }));
  const document = {
    readyState: 'complete',
    body: { dataset: { page: '' } },
    createElement,
    getElementById: id => nodes.get(id) || null,
    addEventListener() {}
  };
  const sandbox = { document, console, URL, URLSearchParams, setTimeout, clearTimeout };
  sandbox.window = sandbox;
  vm.createContext(sandbox);
  vm.runInContext(apiSource, sandbox, { filename: 'api.js' });
  vm.runInContext(paySource, sandbox, { filename: 'pay.js' });
  return { sandbox, document, nodes, api: sandbox.QidiPayApi, pay: sandbox.QidiPay };
}

function createClientStub(options = {}) {
  const calls = [];
  const walletCalls = [];
  // confirm 只返回 MockConfirmResponse；页面会紧接着 GET 订单，这里模拟服务端状态迁移。
  let confirmedStatus = null;
  const client = {
    async getWallet() {
      walletCalls.push(calls.length);
      if (options.walletError) throw options.walletError;
      return options.wallet || WALLET;
    },
    async getPackages() {
      if (options.packagesError) throw options.packagesError;
      return options.packages || PACKAGES;
    },
    async createOrder(packageId, idempotencyKey) {
      calls.push({ type: 'createOrder', packageId, idempotencyKey });
      if (options.createOrderError) throw options.createOrderError;
      return options.order || orderPayload('pending');
    },
    async getOrder(orderId) {
      calls.push({ type: 'getOrder', orderId });
      if (options.getOrderError) throw options.getOrderError;
      if (options.remoteOrder) return options.remoteOrder;
      return orderPayload(confirmedStatus || 'pending');
    },
    async confirmMockPayment(orderId, outcome) {
      calls.push({ type: 'confirmMockPayment', orderId, outcome });
      if (options.confirmError) throw options.confirmError;
      confirmedStatus = { success: 'paid', fail: 'failed', expire: 'expired' }[outcome];
      return {
        order_id: orderId,
        outcome,
        order_status: confirmedStatus,
        duplicate: false,
        usage_credits: 0,
        project_credits: 0,
        wallet: WALLET
      };
    },
    async exchangeTicket(ticket) {
      calls.push({ type: 'exchangeTicket', ticket });
      if (options.authError) throw options.authError;
      return { user_id: 'u_1', csrf_token: 'csrf-1', expires_at: '2026-12-07T22:00:00+08:00' };
    }
  };
  return { client, calls, walletCalls };
}

async function setupIndex(options = {}) {
  const env = createSandbox(IDS.index);
  const stub = createClientStub(options);
  const pages = env.pay.createPages({
    document: env.document,
    location: { search: '' },
    client: stub.client,
    navigate() {},
    idempotencyKey: () => 'idem-test-1'
  });
  await pages.initIndex();
  return { env, stub, pages };
}

const cardButton = card => card.children.find(child => child.tagName === 'BUTTON');

test('三个页面完整包含双额度、套餐分组与订单/结果节点', () => {
  for (const [page, ids] of Object.entries(IDS)) {
    const html = read(PAGES[page]);
    for (const id of ids) assert.ok(html.includes(`id="${id}"`), `${PAGES[page]} 缺少节点 #${id}`);
  }
  const html = read(PAGES.index);
  for (const label of ['使用量额度', '项目次数', '使用量包', '项目次数包', '组合包']) {
    assert.ok(html.includes(label), `首页缺少文案「${label}」`);
  }
  for (const kind of ['usage', 'project', 'combo']) {
    assert.match(html, new RegExp(`data-kind="${kind}"`), `首页缺少套餐分组 ${kind}`);
  }
  for (const label of ['模拟支付成功', '模拟支付失败', '模拟支付过期']) {
    assert.ok(html.includes(label), `首页缺少沙箱按钮「${label}」`);
  }
  assert.ok(!html.includes('模拟处理中'), '沙箱按钮不应保留 processing 语义');
  assert.match(html, /<body data-page="index">/);
  assert.match(read(PAGES.login), /<body data-page="login">/);
  assert.match(read(PAGES.success), /<body data-page="success">/);
});

test('页面资源同源、无内联脚本样式，并声明 CSP 与 noindex', () => {
  for (const [page, file] of Object.entries(PAGES)) {
    const html = read(file);
    assert.match(html, /Content-Security-Policy/, `${page} 缺少 CSP`);
    assert.match(html, /name="robots" content="noindex/, `${page} 应禁止收录`);
    assert.ok(!/\bstyle=/.test(html), `${page} 不应使用内联样式`);
    for (const [, tag] of html.matchAll(/<script\b([^>]*)>/g)) {
      assert.match(tag, /\bsrc="\/assets\/[^"]+"/, `${page} 的 script 必须外链到 /assets`);
    }
    for (const [, url] of html.matchAll(/(?:href|src)="([^"]+)"/g)) {
      if (/^(?:https?:|qidiwork:|mailto:|#)/.test(url)) continue;
      const target = path.join(root, url.split('?')[0]);
      if (url.endsWith('/')) assert.ok(fs.existsSync(path.join(target, 'index.html')), `${page} 链接 ${url} 缺少 index.html`);
      else assert.ok(fs.existsSync(target), `${page} 链接 ${url} 指向不存在的文件`);
    }
  }
});

test('源码仅允许固定 CSRF 键，禁止其他 Storage、Cookie 与不安全 HTML 写入', () => {
  const forbidden = [
    [/localStorage/, 'localStorage'],
    [/document\.cookie\s*=/, 'document.cookie 写入'],
    [/\.innerHTML\s*=/, 'innerHTML 赋值'],
    [/\.outerHTML\s*=/, 'outerHTML 赋值'],
    [/document\.write\s*\(/, 'document.write'],
    [/\beval\s*\(/, 'eval'],
    [/new\s+Function\s*\(/, 'new Function'],
    [/\bjwt\b/i, 'JWT 字样']
  ];
  for (const [file, source] of Object.entries(siteSources)) {
    for (const [pattern, label] of forbidden) {
      assert.ok(!pattern.test(source), `${file} 不应出现 ${label}`);
    }
  }
  // 唯一允许的 Storage 键是 qidi_pay_csrf，且只能通过常量键读写。
  assert.ok(apiSource.includes("CSRF_STORAGE_KEY = 'qidi_pay_csrf'"), 'CSRF 固定键必须是 qidi_pay_csrf');
  const storageKeys = [...apiSource.matchAll(/\.(?:setItem|getItem|removeItem)\(\s*([^,)]+)/g)].map(match => match[1].trim());
  assert.ok(storageKeys.length >= 3, '应通过固定键完成 CSRF 的读取、写入与清除');
  for (const key of storageKeys) {
    assert.equal(key, 'CSRF_STORAGE_KEY', `只允许固定键 qidi_pay_csrf，实际使用 ${key}`);
  }
  assert.ok(!/sessionStorage\.(?:setItem|getItem|removeItem)/.test(apiSource), '不得绕过固定键直接操作 sessionStorage');
});

test('源码契约覆盖全部接口与深链构造方式', () => {
  for (const endpoint of [
    '/v1/auth/exchange', '/v1/wallet', '/v1/recharge/packages', '/v1/recharge/orders',
    '/v1/payments/mock/confirm'
  ]) {
    assert.ok(apiSource.includes(endpoint), `api.js 缺少接口 ${endpoint}`);
  }
  assert.ok(apiSource.includes("qidiwork://recharge/return"), '缺少 QidiWork 深链前缀');
  assert.match(apiSource, /new URLSearchParams\(\{\s*order_id:\s*orderId\s*\}\)/, '深链参数必须用 URLSearchParams 构造');
  assert.ok(paySource.includes('X-CSRF-Token') || apiSource.includes('X-CSRF-Token'), 'POST 必须携带 X-CSRF-Token');
  // 登录票据只走 fragment:服务器日志/Referer 都看不到 # 之后的内容。
  assert.ok(apiSource.includes('parseLoginTicket'), 'api.js 缺少 fragment 票据解析');
  assert.ok(paySource.includes('api.parseLoginTicket(locate.hash)'), 'pay.js 必须从 location.hash 读取票据');
  assert.ok(!/new URLSearchParams\(locate\.search[^)]*\)\.get\('ticket'\)/.test(paySource), '登录页不得再从 query 读取票据');
  assert.ok(apiSource.includes('data.items'), '套餐响应必须按 { currency, items } 解析');
  assert.ok(!apiSource.includes('price_cents'), '套餐金额字段必须是 amount_cents');
  for (const outcome of ['success', 'fail', 'expire']) {
    assert.ok(paySource.includes(`'${outcome}'`), `pay.js 缺少沙箱支付结果 ${outcome}`);
  }
  assert.ok(!paySource.includes("'processing'"), '沙箱支付不应保留 processing 结果');
});

test('登录票据只从 fragment 解析，不再读取 query', () => {
  const { api } = createSandbox([]);
  assert.equal(api.parseLoginTicket('#ticket=abc'), 'abc');
  assert.equal(api.parseLoginTicket('ticket=abc'), 'abc');
  assert.equal(api.parseLoginTicket('#ticket=abc%2B%2F%3D'), 'abc+/=');
  assert.equal(api.parseLoginTicket(''), '');
  assert.equal(api.parseLoginTicket('#other=1'), '');
  assert.equal(api.parseLoginTicket(null), '');
});

test('深链只接受合法订单号并用 URLSearchParams 编码', () => {
  const { api } = createSandbox([]);
  assert.equal(api.buildReturnDeepLink('order_9001'), 'qidiwork://recharge/return?order_id=order_9001');
  assert.equal(api.buildReturnDeepLink('QW-2026_12'), 'qidiwork://recharge/return?order_id=QW-2026_12');
  for (const invalid of ['', 'a b', '../etc/passwd', 'x'.repeat(65), 'token=1&x=2', null, undefined, 42]) {
    assert.equal(api.buildReturnDeepLink(invalid), null, `非法订单号 ${String(invalid)} 不应生成深链`);
  }
  assert.equal(api.isValidOrderId('order_9001'), true);
  assert.equal(api.isValidOrderId('a b'), false);
});

test('HTTP 客户端默认同源 /api，可配置跨域基址并使用 Cookie 凭证', async () => {
  const requests = [];
  const fetchStub = async (url, init) => {
    requests.push({ url, init });
    return { ok: true, status: 200, text: async () => JSON.stringify(WALLET) };
  };
  const env = createSandbox([]);
  const sameOrigin = env.api.createClient({ fetch: fetchStub });
  assert.equal(sameOrigin.base, '/api');
  assert.equal(sameOrigin.credentials, 'same-origin');
  await sameOrigin.getWallet();
  assert.equal(requests[0].url, '/api/v1/wallet');
  assert.equal(requests[0].init.method, 'GET');
  assert.equal(requests[0].init.credentials, 'same-origin');

  env.sandbox.__QIDI_PAY_API__ = 'https://pay-api.qidiai.ltd/api/';
  const remote = env.api.createClient({ fetch: fetchStub });
  assert.equal(remote.base, 'https://pay-api.qidiai.ltd/api');
  assert.equal(remote.credentials, 'include');
  await remote.exchangeTicket('ticket-1');
  assert.equal(requests[1].url, 'https://pay-api.qidiai.ltd/api/v1/auth/exchange');
  assert.equal(requests[1].init.method, 'POST');
  assert.deepEqual(JSON.parse(requests[1].init.body), { ticket: 'ticket-1' });
  assert.equal(requests[1].init.headers['Content-Type'], 'application/json');
});

test('同一页面内 exchange 后 POST 携带 X-CSRF-Token 且 GET 不带', async () => {
  const requests = [];
  const responses = [
    { user_id: 'u_1', csrf_token: 'csrf-abc', expires_at: '2026-12-07T22:00:00+08:00' },
    orderPayload('pending'),
    WALLET
  ];
  const fetchStub = async (url, init) => {
    requests.push({ url, init });
    const body = responses[requests.length - 1];
    return { ok: true, status: 200, text: async () => JSON.stringify(body) };
  };
  const env = createSandbox([]);
  const client = env.api.createClient({ fetch: fetchStub });

  await client.exchangeTicket('ticket-1');
  assert.equal(requests[0].init.headers['X-CSRF-Token'], undefined, '交换票据本身不需要 CSRF');

  await client.createOrder('pk_usage_100k', 'idem-1');
  assert.equal(requests[1].init.headers['X-CSRF-Token'], 'csrf-abc', 'POST 必须携带交换得到的 CSRF token');

  await client.getWallet();
  assert.equal(requests[2].init.headers['X-CSRF-Token'], undefined, 'GET 不携带 CSRF token');
  assert.equal(env.sandbox.localStorage, undefined, '不得使用 localStorage');
});

function createSessionStorageStub() {
  const data = new Map();
  return {
    getItem(key) { return data.has(key) ? data.get(key) : null; },
    setItem(key, value) { data.set(key, String(value)); },
    removeItem(key) { data.delete(key); },
    get length() { return data.size; }
  };
}

test('CSRF 仅通过固定 sessionStorage 键跨页恢复，401 时清除', async () => {
  const storage = createSessionStorageStub();

  // 登录页：exchange 成功后写入唯一固定键。
  const login = createSandbox([]);
  login.sandbox.sessionStorage = storage;
  const loginClient = login.api.createClient({
    fetch: async () => ({
      ok: true, status: 200,
      text: async () => JSON.stringify({ user_id: 'u_1', csrf_token: 'csrf-persist', expires_at: '2026-12-07T22:00:00+08:00' })
    })
  });
  await loginClient.exchangeTicket('ticket-1');
  assert.equal(storage.getItem('qidi_pay_csrf'), 'csrf-persist');
  assert.equal(storage.length, 1, 'Storage 中只允许存在 qidi_pay_csrf 一个键');

  // 首页：新 client 从固定键恢复，POST 带 header。
  const index = createSandbox([]);
  index.sandbox.sessionStorage = storage;
  const indexRequests = [];
  const indexClient = index.api.createClient({
    fetch: async (url, init) => {
      indexRequests.push({ url, init });
      return { ok: true, status: 200, text: async () => JSON.stringify(orderPayload('pending')) };
    }
  });
  await indexClient.createOrder('pk_usage_100k', 'idem-1');
  assert.equal(indexRequests[0].init.headers['X-CSRF-Token'], 'csrf-persist');

  // 401：清除固定键，页面层随后展示重新登录。
  const expired = createSandbox([]);
  expired.sandbox.sessionStorage = storage;
  const expiredClient = expired.api.createClient({
    fetch: async () => ({
      ok: false, status: 401,
      text: async () => JSON.stringify({ error: { code: 'unauthenticated', message: '登录已失效' } })
    })
  });
  await assert.rejects(() => expiredClient.getWallet(), error => error.status === 401);
  assert.equal(storage.getItem('qidi_pay_csrf'), null, '401 必须清除 CSRF');
});

test('首页 401 时清除固定 CSRF 键并展示重新登录入口', async () => {
  const storage = createSessionStorageStub();
  storage.setItem('qidi_pay_csrf', 'csrf-stale');
  const env = createSandbox(IDS.index);
  env.sandbox.sessionStorage = storage;
  const client = env.api.createClient({
    fetch: async () => ({
      ok: false, status: 401,
      text: async () => JSON.stringify({ error: { code: 'unauthenticated', message: '登录状态已失效，请回到 QidiWork 重新进入充值页。' } })
    })
  });
  const pages = env.pay.createPages({
    document: env.document, location: { search: '' }, client, navigate() {}
  });
  await pages.initIndex();

  assert.equal(storage.getItem('qidi_pay_csrf'), null, '401 必须清除 sessionStorage 中的 CSRF');
  assert.equal(env.nodes.get('sessionGate').hidden, false, '401 应展示重新登录入口');
  assert.match(env.nodes.get('sessionMessage').textContent, /重新进入充值页/);
});

test('HTTP 客户端把状态码与网络异常转成可展示的错误', async () => {
  const env = createSandbox([]);
  const respond = (status, body) => async () => ({ ok: status >= 200 && status < 300, status, text: async () => body });
  const unauthorized = env.api.createClient({ fetch: respond(401, JSON.stringify({ error: { code: 'ticket_invalid', message: '票据无效' } })) });
  await assert.rejects(() => unauthorized.getWallet(), error => {
    assert.equal(error.name, 'ApiError');
    assert.equal(error.status, 401);
    assert.equal(error.code, 'ticket_invalid');
    assert.equal(error.message, '票据无效');
    return true;
  });
  const serverError = env.api.createClient({ fetch: respond(503, '') });
  await assert.rejects(() => serverError.getWallet(), error => error.status === 503 && error.retryable === true);
  const network = env.api.createClient({ fetch: async () => { throw new TypeError('offline'); } });
  await assert.rejects(() => network.getWallet(), error => error.code === 'network_error' && error.retryable === true);
  const broken = env.api.createClient({ fetch: respond(200, '<html>') });
  await assert.rejects(() => broken.getWallet(), error => error.code === 'invalid_response');
  const missing = env.api.createClient({ fetch: respond(404, JSON.stringify({ code: 'order_not_found', message: '订单不存在' })) });
  await assert.rejects(() => missing.getOrder('order_1'), error => error.status === 404 && error.message === '订单不存在');
  assert.equal(missing.base, '/api');
});

test('响应契约校验：额度、套餐与订单字段缺失或非法时拒绝渲染', () => {
  const { api } = createSandbox([]);
  const wallet = api.parseWallet({ usage_credits: 10, project_credits: 2 });
  assert.equal(wallet.usage_credits, 10);
  assert.equal(wallet.project_credits, 2);
  assert.equal(wallet.updated_at, '');
  assert.throws(() => api.parseWallet({ usage_credits: 10 }), /数据格式不正确/);
  assert.throws(() => api.parseWallet({ usage_credits: -1, project_credits: 2 }), /数据格式不正确/);

  const parsed = api.parsePackages(PACKAGES);
  assert.equal(parsed.map(item => item.kind).join(','), 'usage,project,combo');
  assert.equal(parsed[0].amount_cents, 1900);
  assert.equal(parsed[0].project_credits, 0);
  assert.equal(parsed[1].usage_credits, 0);
  assert.equal(parsed[1].currency, 'CNY');
  assert.equal(parsed[2].currency, 'CNY');
  assert.throws(() => api.parsePackages({ items: [{ id: 'x', name: 'x', amount_cents: 1, usage_credits: 0, project_credits: 0 }] }), /数据格式不正确/);
  assert.throws(() => api.parsePackages({ items: [{ id: 'x', name: 'x', usage_credits: 1, project_credits: 0 }] }), /数据格式不正确/);
  assert.throws(() => api.parsePackages({ packages: [{ id: 'x', name: 'x', amount_cents: 1, usage_credits: 1 }] }), /数据格式不正确/, '旧 { packages } 结构应被拒绝');
  assert.throws(() => api.parsePackages({}), /数据格式不正确/);

  const order = api.parseOrder(orderPayload('paid'));
  assert.equal(order.status, 'paid');
  assert.equal(order.credits.usage_credits, 300000);
  assert.equal(order.credits.project_credits, 3);
  assert.equal(order.order_no, 'order_9001', '没有 order_no 时回退订单 id');
  assert.equal(api.parseOrder(flatOrder('pending')).order_no, 'order_9001');
  assert.equal(api.parseOrder(orderPayload('created')).status, 'pending', 'created 瞬态按 pending 展示');
  assert.equal(api.parseOrder(orderPayload('pending', { order_no: 'QW-1' })).order_no, 'QW-1');
  assert.throws(() => api.parseOrder(orderPayload('unknown')), /数据格式不正确/);
  assert.throws(() => api.parseOrder(orderPayload('paid', { id: 'a b' })), /数据格式不正确/);
  assert.throws(() => api.parseOrder(flatOrder('paid', { usage_credits: undefined })), /数据格式不正确/);
  assert.throws(() => api.parseOrder({ order: { id: 'order_1', status: 'paid' } }), /数据格式不正确/);
  assert.throws(() => api.parseOrder({}), /数据格式不正确/);
  assert.throws(() => api.parseOrder(orderPayload('constructor')), /数据格式不正确/);
  assert.throws(() => api.parsePackages({ items: Array.from({ length: 201 }, () => PACKAGES.items[0]) }), /数据格式不正确/);
});

test('格式化：千分位额度、人民币金额与状态中文名', () => {
  const { api } = createSandbox([]);
  assert.equal(api.formatCredits(1234567), '1,234,567');
  assert.equal(api.formatCredits(0), '0');
  assert.equal(api.formatCredits(null), '—');
  assert.equal(api.formatPrice(19900, 'CNY'), '¥199.00');
  assert.equal(api.formatPrice(500, 'USD'), '$5.00');
  assert.equal(api.formatPrice(500, 'EUR'), '5.00 EUR');
  assert.equal(api.formatPrice(null, 'CNY'), '—');
  assert.equal(api.orderStatusLabel('failed'), '支付失败');
  assert.equal(api.orderStatusLabel('nope'), '未知状态');
  assert.equal(api.describeCredits({ usage_credits: 300000, project_credits: 3 }), '+300,000 使用量 · +3 项目次数');
  assert.equal(api.describeCredits({ usage_credits: 0, project_credits: 5 }), '+5 项目次数');
});

test('登录回调：从 fragment 读取票据，交换成功后清除 fragment 并跳转套餐页', async () => {
  const env = createSandbox(IDS.login);
  const stub = createClientStub();
  const navigations = [];
  const replaced = [];
  const pages = env.pay.createPages({
    document: env.document,
    location: { hash: '#ticket=ticket-abc', pathname: '/login', search: '' },
    history: { replaceState: (...args) => replaced.push(args) },
    client: stub.client,
    navigate: (url, replace) => navigations.push({ url, replace })
  });
  await pages.initLogin();
  assert.deepEqual(stub.calls[0], { type: 'exchangeTicket', ticket: 'ticket-abc' });
  assert.deepEqual(replaced, [ [ null, '', '/login' ] ], '交换成功后必须清除 fragment');
  assert.deepEqual(navigations, [ { url: '/', replace: true } ]);
  assert.match(env.nodes.get('loginStatus').textContent, /登录成功/);
  assert.equal(env.nodes.get('loginSpinner').hidden, true);
  assert.equal(env.nodes.get('loginError').hidden, true);

  // 历史 query 链接不再读取:票据只允许走 fragment。
  const legacy = createSandbox(IDS.login);
  const legacyStub = createClientStub();
  const legacyPages = legacy.pay.createPages({
    document: legacy.document,
    location: { hash: '', pathname: '/login', search: '?ticket=legacy-query' },
    client: legacyStub.client,
    navigate() {}
  });
  await legacyPages.initLogin();
  assert.equal(legacyStub.calls.length, 0, 'query 中的 ticket 必须被忽略');
  assert.match(legacy.nodes.get('loginError').textContent, /ticket/);
});

test('登录回调：缺票据或票据失效时给出明确提示与重试策略', async () => {
  const missing = createSandbox(IDS.login);
  const missingStub = createClientStub();
  const missingPages = missing.pay.createPages({
    document: missing.document, location: { hash: '', pathname: '/login', search: '' }, client: missingStub.client, navigate() {}
  });
  await missingPages.initLogin();
  assert.equal(missingStub.calls.length, 0);
  assert.match(missing.nodes.get('loginError').textContent, /ticket/);
  assert.equal(missing.nodes.get('loginRetry').hidden, true);
  assert.equal(missing.nodes.get('loginSpinner').hidden, true);

  const expired = createSandbox(IDS.login);
  const authError = new expired.api.ApiError('ticket expired', { status: 401, code: 'ticket_expired' });
  const expiredPages = expired.pay.createPages({
    document: expired.document, location: { hash: '#ticket=bad', pathname: '/login', search: '' }, client: createClientStub({ authError }).client, navigate() {}
  });
  await expiredPages.initLogin();
  assert.match(expired.nodes.get('loginError').textContent, /重新进入充值页/);
  assert.equal(expired.nodes.get('loginRetry').hidden, true);

  const flaky = createSandbox(IDS.login);
  const networkError = new flaky.api.ApiError('网络连接失败，请检查网络后重试。', { status: 0, code: 'network_error', retryable: true });
  const flakyStub = createClientStub({ authError: networkError });
  const flakyPages = flaky.pay.createPages({
    document: flaky.document, location: { hash: '#ticket=retry', pathname: '/login', search: '' }, client: flakyStub.client, navigate() {}
  });
  await flakyPages.initLogin();
  assert.match(flaky.nodes.get('loginError').textContent, /网络连接失败/);
  assert.equal(flaky.nodes.get('loginRetry').hidden, false);
  // 重试只允许一次请求，重复点击不能因重复绑定监听器而并发多发。
  await flaky.nodes.get('loginRetry').click();
  await flaky.nodes.get('loginRetry').click();
  assert.equal(flakyStub.calls.filter(call => call.type === 'exchangeTicket').length, 3);
});

test('首页渲染双额度与三类套餐，金额与额度文案来自接口', async () => {
  const { env } = await setupIndex();
  assert.equal(env.nodes.get('usageCredits').textContent, '1,234,567');
  assert.equal(env.nodes.get('projectCredits').textContent, '8');
  assert.match(env.nodes.get('walletUpdated').textContent, /额度更新于/);
  assert.equal(env.nodes.get('walletError').hidden, true);
  assert.equal(env.nodes.get('refreshWallet').disabled, false);
  assert.match(env.nodes.get('packagesHint').textContent, /3 个套餐/);

  const usage = env.nodes.get('listUsage').children;
  const project = env.nodes.get('listProject').children;
  const combo = env.nodes.get('listCombo').children;
  assert.equal(usage.length, 1);
  assert.equal(project.length, 1);
  assert.equal(combo.length, 1);
  assert.equal(usage[0].dataset.packageId, 'pk_usage_100k');
  assert.equal(project[0].dataset.packageId, 'pk_project_5');
  assert.equal(combo[0].dataset.packageId, 'pk_combo_300k_3');
  const text = node => node.children.map(child => child.textContent).join(' ');
  assert.match(text(usage[0]), /入门使用量包/);
  assert.match(text(usage[0]), /¥19\.00/);
  assert.match(text(usage[0]), /\+100,000 使用量/);
  assert.match(text(project[0]), /\+5 项目次数/);
  assert.match(text(combo[0]), /\+300,000 使用量 · \+3 项目次数/);
  assert.equal(cardButton(combo[0]).textContent, '立即购买');
});

test('创建订单展示订单号、金额与状态，并带幂等键', async () => {
  const { env, stub } = await setupIndex();
  const card = env.nodes.get('listCombo').children[0];
  await cardButton(card).click();

  assert.equal(stub.calls.filter(call => call.type === 'createOrder').length, 1);
  assert.equal(stub.calls[0].packageId, 'pk_combo_300k_3');
  assert.equal(stub.calls[0].idempotencyKey, 'idem-test-1');
  assert.equal(env.nodes.get('orderPanel').hidden, false);
  assert.equal(env.nodes.get('orderNo').textContent, 'order_9001');
  assert.equal(env.nodes.get('orderAmount').textContent, '¥199.00');
  assert.equal(env.nodes.get('orderStatus').textContent, '待支付');
  assert.equal(env.nodes.get('orderStatus').dataset.state, 'pending');
  assert.match(env.nodes.get('orderMessage').textContent, /选择沙箱支付结果/);
  assert.match(env.nodes.get('orderCredits').textContent, /\+300,000 使用量/);
  assert.equal(env.nodes.get('mockPay').hidden, false);
  assert.equal(env.nodes.get('goSuccess').hidden, true);
});

test('沙箱支付成功：状态、额度刷新与结果页链接同步更新', async () => {
  const { env, stub } = await setupIndex();
  await cardButton(env.nodes.get('listCombo').children[0]).click();
  const walletCallsBefore = stub.walletCalls.length;
  await env.nodes.get('paySuccess').click();

  // confirm 之后必须再 GET 订单拿最新状态。
  const confirmIndex = stub.calls.findIndex(call => call.type === 'confirmMockPayment');
  assert.deepEqual(stub.calls[confirmIndex], { type: 'confirmMockPayment', orderId: 'order_9001', outcome: 'success' });
  assert.deepEqual(stub.calls[confirmIndex + 1], { type: 'getOrder', orderId: 'order_9001' });
  assert.equal(env.nodes.get('orderStatus').textContent, '已支付');
  assert.equal(env.nodes.get('orderStatus').dataset.state, 'paid');
  assert.match(env.nodes.get('orderMessage').textContent, /额度已到账/);
  assert.equal(env.nodes.get('mockPay').hidden, true);
  assert.equal(env.nodes.get('goSuccess').hidden, false);
  assert.equal(env.nodes.get('goSuccess').getAttribute('href'), '/success?order_id=order_9001');
  assert.equal(stub.walletCalls.length, walletCallsBefore + 1, '支付成功后必须刷新额度');
  assert.equal(env.nodes.get('paySuccess').disabled, false);
});

test('沙箱支付失败：隐藏支付按钮并引导重新下单', async () => {
  const { env, stub } = await setupIndex();
  await cardButton(env.nodes.get('listUsage').children[0]).click();
  await env.nodes.get('payFailure').click();

  assert.deepEqual(
    stub.calls.find(call => call.type === 'confirmMockPayment'),
    { type: 'confirmMockPayment', orderId: 'order_9001', outcome: 'fail' }
  );
  assert.equal(env.nodes.get('orderStatus').textContent, '支付失败');
  assert.match(env.nodes.get('orderMessage').textContent, /重新选择套餐下单/);
  assert.equal(env.nodes.get('mockPay').hidden, true);
  assert.equal(env.nodes.get('newOrder').hidden, false);
  assert.equal(env.nodes.get('goSuccess').hidden, true);
  assert.equal(env.nodes.get('payFailure').disabled, false);
});

test('沙箱支付过期：提示重新选择套餐', async () => {
  const { env, stub } = await setupIndex();
  await cardButton(env.nodes.get('listUsage').children[0]).click();
  await env.nodes.get('payExpire').click();

  assert.deepEqual(
    stub.calls.find(call => call.type === 'confirmMockPayment'),
    { type: 'confirmMockPayment', orderId: 'order_9001', outcome: 'expire' }
  );
  assert.equal(env.nodes.get('orderStatus').textContent, '已过期');
  assert.match(env.nodes.get('orderMessage').textContent, /重新选择套餐/);
  assert.equal(env.nodes.get('refreshOrder').hidden, true);
  assert.equal(env.nodes.get('mockPay').hidden, true);
  assert.equal(env.nodes.get('newOrder').hidden, false);
  assert.equal(env.nodes.get('goSuccess').hidden, true);
  assert.equal(env.nodes.get('payExpire').disabled, false);
});

test('订单过期：明确提示并允许重新下单', async () => {
  const env = createSandbox(IDS.index);
  const orderError = new env.api.ApiError('订单已过期，请重新下单。', { status: 410, code: 'order_expired' });
  const stub = createClientStub({ createOrderError: orderError });
  const pages = env.pay.createPages({
    document: env.document, location: { search: '' }, client: stub.client, navigate() {}
  });
  await pages.initIndex();
  await cardButton(env.nodes.get('listUsage').children[0]).click();

  assert.match(env.nodes.get('orderError').textContent, /订单已过期/);
  assert.equal(env.nodes.get('mockPay').hidden, true);
  assert.equal(env.nodes.get('newOrder').hidden, false);
  assert.equal(env.nodes.get('refreshOrder').hidden, true);
  // 失败重试必须复用同一幂等键，避免网络抖动造成重复订单。
  await cardButton(env.nodes.get('listUsage').children[0]).click();
  assert.equal(stub.calls[1].idempotencyKey, stub.calls[0].idempotencyKey);
});

test('确认支付时报过期：切回套餐选择并隐藏沙箱按钮', async () => {
  const env = createSandbox(IDS.index);
  const orderError = new env.api.ApiError('订单已过期，请重新下单。', { status: 410 });
  const stub = createClientStub({ confirmError: orderError });
  const pages = env.pay.createPages({
    document: env.document, location: { search: '' }, client: stub.client, navigate() {}
  });
  await pages.initIndex();
  await cardButton(env.nodes.get('listUsage').children[0]).click();
  await env.nodes.get('paySuccess').click();

  assert.match(env.nodes.get('orderError').textContent, /订单已过期/);
  assert.equal(env.nodes.get('mockPay').hidden, true);
  assert.equal(env.nodes.get('newOrder').hidden, false);
  assert.equal(env.nodes.get('refreshOrder').hidden, false);
});

test('额度接口 401 时展示重新登录入口并停用购买', async () => {
  const env = createSandbox(IDS.index);
  const unauthorized = new env.api.ApiError('登录状态已失效，请回到 QidiWork 重新进入充值页。', { status: 401 });
  const stub = createClientStub({ walletError: unauthorized });
  const pages = env.pay.createPages({
    document: env.document, location: { search: '' }, client: stub.client, navigate() {}
  });
  await pages.initIndex();

  assert.equal(env.nodes.get('sessionGate').hidden, false);
  assert.match(env.nodes.get('sessionMessage').textContent, /重新进入充值页/);
  assert.equal(env.nodes.get('packagesSection').hidden, true);
  assert.equal(env.nodes.get('walletError').hidden, false);
  assert.match(env.nodes.get('walletError').textContent, /登录状态已失效/);
});

test('套餐接口失败时保留重试按钮且不渲染空套餐', async () => {
  const env = createSandbox(IDS.index);
  const serverError = new env.api.ApiError('服务暂时不可用，请稍后重试。', { status: 503, retryable: true });
  const stub = createClientStub({ packagesError: serverError });
  const pages = env.pay.createPages({
    document: env.document, location: { search: '' }, client: stub.client, navigate() {}
  });
  await pages.initIndex();

  assert.equal(env.nodes.get('packagesError').hidden, false);
  assert.equal(env.nodes.get('retryPackages').hidden, false);
  assert.equal(env.nodes.get('listUsage').children.length, 0);
  assert.equal(env.nodes.get('listProject').children.length, 0);
  assert.equal(env.nodes.get('listCombo').children.length, 0);
});

test('结果页成功：展示到账额度与带订单号的 QidiWork 深链', async () => {
  const env = createSandbox(IDS.success);
  const stub = createClientStub({ remoteOrder: orderPayload('paid') });
  const pages = env.pay.createPages({
    document: env.document, location: { search: '?order_id=order_9001' }, client: stub.client, navigate() {}
  });
  await pages.initSuccess();

  assert.deepEqual(stub.calls[0], { type: 'getOrder', orderId: 'order_9001' });
  assert.equal(env.nodes.get('successStatus').textContent, '已支付');
  assert.equal(env.nodes.get('successOrderNo').textContent, 'order_9001');
  assert.equal(env.nodes.get('successAmount').textContent, '¥199.00');
  assert.equal(env.nodes.get('successCredits').hidden, false);
  assert.equal(env.nodes.get('successUsage').textContent, '300,000');
  assert.equal(env.nodes.get('successProject').textContent, '3');
  assert.match(env.nodes.get('successMessage').textContent, /额度已到账/);
  assert.equal(env.nodes.get('backToApp').getAttribute('href'), 'qidiwork://recharge/return?order_id=order_9001');
  assert.equal(env.nodes.get('retryOrderLoad').hidden, true);
  assert.equal(env.nodes.get('newOrderLink').hidden, true);
});

test('结果页失败与过期状态提示不同的后续动作', async () => {
  const failed = createSandbox(IDS.success);
  const failedPages = failed.pay.createPages({
    document: failed.document, location: { search: '?order_id=order_9001' },
    client: createClientStub({ remoteOrder: flatOrder('failed') }).client, navigate() {}
  });
  await failedPages.initSuccess();
  assert.equal(failed.nodes.get('successStatus').textContent, '支付失败');
  assert.equal(failed.nodes.get('successCredits').hidden, true);
  assert.equal(failed.nodes.get('retryOrderLoad').hidden, true);
  assert.equal(failed.nodes.get('newOrderLink').hidden, false);
  assert.match(failed.nodes.get('successMessage').textContent, /重新选择套餐下单/);

  const expired = createSandbox(IDS.success);
  const expiredPages = expired.pay.createPages({
    document: expired.document, location: { search: '?order_id=order_9001' },
    client: createClientStub({ remoteOrder: flatOrder('expired') }).client, navigate() {}
  });
  await expiredPages.initSuccess();
  assert.equal(expired.nodes.get('successStatus').textContent, '已过期');
  assert.equal(expired.nodes.get('newOrderLink').hidden, false);
  assert.match(expired.nodes.get('successMessage').textContent, /重新选择套餐/);
});

test('结果页缺少或非法订单号、会话失效时给出可恢复提示', async () => {
  const missing = createSandbox(IDS.success);
  const missingStub = createClientStub();
  const missingPages = missing.pay.createPages({
    document: missing.document, location: { search: '' }, client: missingStub.client, navigate() {}
  });
  await missingPages.initSuccess();
  assert.equal(missingStub.calls.length, 0);
  assert.match(missing.nodes.get('successError').textContent, /缺少订单号/);
  assert.equal(missing.nodes.get('successCredits').hidden, true);
  assert.equal(missing.nodes.get('backToApp').getAttribute('href'), 'qidiwork://recharge/return');

  const invalid = createSandbox(IDS.success);
  const invalidStub = createClientStub();
  const invalidPages = invalid.pay.createPages({
    document: invalid.document, location: { search: '?order_id=..%2Fsecret' }, client: invalidStub.client, navigate() {}
  });
  await invalidPages.initSuccess();
  assert.equal(invalidStub.calls.length, 0);
  assert.match(invalid.nodes.get('successError').textContent, /订单号格式不正确/);

  const unauthorized = createSandbox(IDS.success);
  const authError = new unauthorized.api.ApiError('登录状态已失效，请回到 QidiWork 重新进入充值页。', { status: 401 });
  const unauthorizedPages = unauthorized.pay.createPages({
    document: unauthorized.document, location: { search: '?order_id=order_9001' },
    client: createClientStub({ getOrderError: authError }).client, navigate() {}
  });
  await unauthorizedPages.initSuccess();
  assert.match(unauthorized.nodes.get('successError').textContent, /登录状态已失效/);
  assert.equal(unauthorized.nodes.get('retryOrderLoad').hidden, true);
});

test('重新下单清空订单面板，避免复用旧订单号', async () => {
  const { env, pages } = await setupIndex();
  await cardButton(env.nodes.get('listCombo').children[0]).click();
  pages.resetOrder();

  assert.equal(env.nodes.get('orderPanel').hidden, true);
  assert.equal(env.nodes.get('orderNo').textContent, '—');
  assert.equal(env.nodes.get('orderAmount').textContent, '—');
  assert.equal(env.nodes.get('orderMessage').textContent, '');
  await env.nodes.get('paySuccess').click();
  assert.match(env.nodes.get('orderError').textContent, /请先选择套餐/);
});