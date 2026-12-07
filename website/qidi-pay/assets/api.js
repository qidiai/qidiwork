/**
 * QidiWork 充值中心 · HTTP 客户端与数据契约
 *
 * 设计约束：
 * 1. 会话只存在于服务端下发的 HttpOnly Cookie 中，本文件不读写任何 Storage。
 * 2. 默认请求同源 `/api`，可用 window.__QIDI_PAY_API__ 覆盖（绝对地址需 HTTPS）。
 * 3. 所有响应在这里做一次显式校验，页面层只消费已验证的数据结构。
 */
(function (global) {
  'use strict';

  var DEFAULT_BASE = '/api';
  var RETURN_DEEPLINK_BASE = 'qidiwork://recharge/return';
  var ORDER_ID_PATTERN = /^[A-Za-z0-9_-]{1,64}$/;
  // 唯一允许落盘的键：CSRF token。会话凭证与登录票据一律不写入任何 Storage。
  var CSRF_STORAGE_KEY = 'qidi_pay_csrf';

  var PACKAGE_KINDS = { usage: '使用量包', project: '项目次数包', combo: '组合包' };

  var ORDER_STATUS = {
    pending: '待支付',
    paid: '已支付',
    failed: '支付失败',
    expired: '已过期',
    cancelled: '已取消'
  };

  // 服务端套餐没有 kind 字段，按到账的两类额度推断分组。
  var USAGE_KIND = 'usage';
  var PROJECT_KIND = 'project';
  var COMBO_KIND = 'combo';

  var STATUS_MESSAGES = {
    400: '请求参数有误，请刷新页面后重试。',
    401: '登录状态已失效，请回到 QidiWork 重新进入充值页。',
    403: '当前账号无权执行该操作。',
    404: '请求的资源不存在或已下线。',
    409: '订单或登录票据状态冲突，请重新操作。',
    410: '订单或登录票据已过期，请重新发起。',
    422: '提交的信息不完整，请检查后重试。',
    429: '操作过于频繁，请稍后再试。',
    500: '服务暂时不可用，请稍后重试。',
    502: '服务暂时不可用，请稍后重试。',
    503: '服务暂时不可用，请稍后重试。',
    504: '服务响应超时，请稍后重试。'
  };

  function ApiError(message, options) {
    var opts = options || {};
    this.name = 'ApiError';
    this.message = message;
    this.status = typeof opts.status === 'number' ? opts.status : 0;
    this.code = opts.code || '';
    this.retryable = opts.retryable === true;
  }
  ApiError.prototype = Object.create(Error.prototype);
  ApiError.prototype.constructor = ApiError;

  function contractError() {
    return new ApiError('服务返回的数据格式不正确，请稍后重试。', {
      status: 0,
      code: 'invalid_response',
      retryable: false
    });
  }

  function normalizeBase(value) {
    if (typeof value !== 'string' || !value.trim()) return DEFAULT_BASE;
    return value.trim().replace(/\/+$/, '');
  }

  function toInteger(value) {
    if (typeof value === 'number' && Number.isFinite(value) && value >= 0) return Math.trunc(value);
    if (typeof value === 'string' && /^\d+$/.test(value)) return Number(value);
    return null;
  }

  function readString(value) {
    return typeof value === 'string' ? value : '';
  }

  // 只认自有键，避免 'toString' / 'constructor' 之类的原型键通过枚举校验。
  function hasOwn(map, key) {
    return Object.prototype.hasOwnProperty.call(map, key);
  }

  function readLimitedString(value, maxLength) {
    var text = readString(value);
    return text.length <= maxLength ? text : '';
  }

  // sessionStorage 在隐私模式或受限环境可能直接抛错，这里全部降级为内存。
  function csrfStorage() {
    try {
      var store = global.sessionStorage;
      return store && typeof store.getItem === 'function' ? store : null;
    } catch (error) {
      return null;
    }
  }

  function readStoredCsrf() {
    var store = csrfStorage();
    if (!store) return '';
    try {
      var value = store.getItem(CSRF_STORAGE_KEY);
      return typeof value === 'string' ? value : '';
    } catch (error) {
      return '';
    }
  }

  function writeStoredCsrf(token) {
    var store = csrfStorage();
    if (!store) return;
    try {
      store.setItem(CSRF_STORAGE_KEY, token);
    } catch (error) {
      /* Storage 不可写时退化为仅当前页面内存保存。 */
    }
  }

  function clearStoredCsrf() {
    var store = csrfStorage();
    if (!store) return;
    try {
      store.removeItem(CSRF_STORAGE_KEY);
    } catch (error) {
      /* ignore */
    }
  }

  function createClient(options) {
    var opts = options || {};
    var fetchImpl = opts.fetch || (typeof global.fetch === 'function' ? global.fetch.bind(global) : null);
    if (!fetchImpl) throw new Error('当前环境缺少 fetch 支持，无法连接充值服务。');

    var configured = opts.base !== undefined ? opts.base : global.__QIDI_PAY_API__;
    var base = normalizeBase(configured);
    var crossOrigin = /^https?:\/\//i.test(base);
    var credentials = opts.credentials || (crossOrigin ? 'include' : 'same-origin');
    // 优先从固定 sessionStorage 键恢复（登录页写入、首页恢复），否则为当前页面内存。
    var csrfToken = readStoredCsrf();

    function request(method, path, payload) {
      var init = {
        method: method,
        credentials: credentials,
        headers: { Accept: 'application/json' }
      };
      if (payload !== undefined) {
        init.headers['Content-Type'] = 'application/json';
        init.body = JSON.stringify(payload);
      }
      if (csrfToken && method !== 'GET' && method !== 'HEAD' && method !== 'OPTIONS') {
        init.headers['X-CSRF-Token'] = csrfToken;
      }

      return fetchImpl(base + path, init).then(function (response) {
        return response.text().then(function (body) {
          var data = null;
          if (body) {
            try {
              data = JSON.parse(body);
            } catch (parseError) {
              data = null;
            }
          }
          if (response.ok) {
            if (data === null) throw contractError();
            return data;
          }
          // 会话失效时同步清掉内存与固定键中的 CSRF，页面随后展示重新登录入口。
          if (response.status === 401) {
            csrfToken = '';
            clearStoredCsrf();
          }
          throw toApiError(response.status, data);
        });
      }, function () {
        throw new ApiError('网络连接失败，请检查网络后重试。', {
          status: 0,
          code: 'network_error',
          retryable: true
        });
      });
    }

    return {
      base: base,
      credentials: credentials,
      exchangeTicket: function (ticket) {
        return request('POST', '/v1/auth/exchange', { ticket: ticket }).then(function (data) {
          var token = data && typeof data === 'object' ? data.csrf_token : '';
          if (typeof token === 'string' && token) {
            csrfToken = token;
            writeStoredCsrf(token);
          }
          return data;
        });
      },
      getWallet: function () {
        return request('GET', '/v1/wallet');
      },
      getPackages: function () {
        return request('GET', '/v1/recharge/packages');
      },
      createOrder: function (packageId, idempotencyKey) {
        return request('POST', '/v1/recharge/orders', {
          package_id: packageId,
          idempotency_key: idempotencyKey
        });
      },
      getOrder: function (orderId) {
        return request('GET', '/v1/recharge/orders/' + encodeURIComponent(orderId));
      },
      confirmMockPayment: function (orderId, outcome) {
        return request('POST', '/v1/payments/mock/confirm', {
          order_id: orderId,
          outcome: outcome
        });
      }
    };
  }

  function toApiError(status, data) {
    var info = data && typeof data === 'object' ? (data.error && typeof data.error === 'object' ? data.error : data) : {};
    var message = readString(info.message) || STATUS_MESSAGES[status] || ('请求失败（HTTP ' + status + '），请稍后重试。');
    return new ApiError(message, {
      status: status,
      code: readString(info.code),
      retryable: status >= 500 || status === 429
    });
  }

  function parseWallet(payload) {
    var data = payload && typeof payload === 'object' ? payload : {};
    var usage = toInteger(data.usage_credits);
    var project = toInteger(data.project_credits);
    if (usage === null || project === null) throw contractError();
    return {
      usage_credits: usage,
      project_credits: project,
      updated_at: readString(data.updated_at)
    };
  }

  var MAX_PACKAGES = 200;

  function inferPackageKind(usage, project) {
    if (usage > 0 && project > 0) return COMBO_KIND;
    if (usage > 0) return USAGE_KIND;
    if (project > 0) return PROJECT_KIND;
    return '';
  }

  function parsePackages(payload) {
    var data = payload && typeof payload === 'object' ? payload : null;
    var list = data ? data.items : null;
    var defaultCurrency = data ? readLimitedString(data.currency, 8) : '';
    if (!Array.isArray(list) || list.length > MAX_PACKAGES) throw contractError();
    return list.map(function (raw) {
      var item = raw && typeof raw === 'object' ? raw : {};
      var id = readLimitedString(item.id, 64);
      var name = readLimitedString(item.name, 80);
      var amountCents = toInteger(item.amount_cents);
      var usage = item.usage_credits === undefined ? 0 : toInteger(item.usage_credits);
      var project = item.project_credits === undefined ? 0 : toInteger(item.project_credits);
      if (!id || !name || amountCents === null || usage === null || project === null) {
        throw contractError();
      }
      var kind = inferPackageKind(usage, project);
      if (!kind) throw contractError();
      return {
        id: id,
        name: name,
        kind: kind,
        description: readLimitedString(item.description, 200),
        amount_cents: amountCents,
        currency: readLimitedString(item.currency, 8) || defaultCurrency || 'CNY',
        usage_credits: usage,
        project_credits: project
      };
    });
  }

  function parseOrder(payload) {
    var container = payload && typeof payload === 'object' ? payload : null;
    if (!container) throw contractError();
    // 兼容扁平 OrderModel 与创建订单的 { order, created } 两种响应。
    var raw = container.order && typeof container.order === 'object' ? container.order : container;
    var id = readString(raw.id);
    // 服务端 transient 的 created 状态对用户等同于待支付。
    var status = raw.status === 'created' ? 'pending' : readString(raw.status);
    var amountCents = toInteger(raw.amount_cents);
    var usage = toInteger(raw.usage_credits);
    var project = toInteger(raw.project_credits);
    if (!isValidOrderId(id) || !hasOwn(ORDER_STATUS, status) || amountCents === null || usage === null || project === null) {
      throw contractError();
    }
    return {
      id: id,
      // 订单模型没有 order_no，界面回退展示 id。
      order_no: readLimitedString(raw.order_no, 64) || id,
      amount_cents: amountCents,
      currency: readString(raw.currency) || 'CNY',
      status: status,
      package_id: readString(raw.package_id),
      created_at: readString(raw.created_at),
      expires_at: readString(raw.expires_at),
      credits: { usage_credits: usage, project_credits: project }
    };
  }

  function isValidOrderId(value) {
    return typeof value === 'string' && ORDER_ID_PATTERN.test(value);
  }

  /**
   * 从 `location.hash` 解析一次性登录票据。
   *
   * GUI 打开的是 `/login#ticket=...`:fragment 不会发给服务器,也不会落进
   * access log / Referer。这里只认 fragment,不再读 query,避免历史链接
   * 把票据留在服务器日志里。
   */
  function parseLoginTicket(hash) {
    if (typeof hash !== 'string') return '';
    var raw = hash.charAt(0) === '#' ? hash.slice(1) : hash;
    if (!raw) return '';
    try {
      return new URLSearchParams(raw).get('ticket') || '';
    } catch (error) {
      return '';
    }
  }

  /** 深链参数统一走 URLSearchParams 编码，避免拼接注入。 */
  function buildReturnDeepLink(orderId) {
    if (!isValidOrderId(orderId)) return null;
    var params = new URLSearchParams({ order_id: orderId });
    return RETURN_DEEPLINK_BASE + '?' + params.toString();
  }

  function formatCredits(value) {
    var number = toInteger(value);
    if (number === null) return '—';
    return String(number).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
  }

  var CURRENCY_SYMBOLS = { CNY: '¥', USD: '$' };

  function formatPrice(cents, currency) {
    var amount = toInteger(cents);
    if (amount === null) return '—';
    var code = readString(currency) || 'CNY';
    var symbol = CURRENCY_SYMBOLS[code];
    var value = (amount / 100).toFixed(2);
    return symbol ? symbol + value : value + ' ' + code;
  }

  function orderStatusLabel(status) {
    return ORDER_STATUS[status] || '未知状态';
  }

  function describeCredits(item) {
    var parts = [];
    if (item.usage_credits > 0) parts.push('+' + formatCredits(item.usage_credits) + ' 使用量');
    if (item.project_credits > 0) parts.push('+' + formatCredits(item.project_credits) + ' 项目次数');
    return parts.join(' · ');
  }

  global.QidiPayApi = {
    DEFAULT_BASE: DEFAULT_BASE,
    RETURN_DEEPLINK_BASE: RETURN_DEEPLINK_BASE,
    PACKAGE_KINDS: PACKAGE_KINDS,
    ORDER_STATUS: ORDER_STATUS,
    ApiError: ApiError,
    createClient: createClient,
    parseWallet: parseWallet,
    parsePackages: parsePackages,
    parseOrder: parseOrder,
    isValidOrderId: isValidOrderId,
    parseLoginTicket: parseLoginTicket,
    buildReturnDeepLink: buildReturnDeepLink,
    formatCredits: formatCredits,
    formatPrice: formatPrice,
    orderStatusLabel: orderStatusLabel,
    describeCredits: describeCredits
  };
})(window);