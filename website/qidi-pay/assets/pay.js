/**
 * QidiWork 充值中心 · 页面控制器
 *
 * 每个页面只负责：取数 → 校验 → 渲染 → 处理状态与重试。
 * 所有来自服务端的文本都通过 textContent 写入，不使用 innerHTML。
 * 登录态只依赖服务端 HttpOnly Cookie，本文件不读写任何 Storage。
 */
(function (global) {
  'use strict';

  var api = global.QidiPayApi;

  var ORDER_MESSAGES = {
    pending: '订单已创建，请选择沙箱支付结果。',
    paid: '支付成功，额度已到账。',
    failed: '支付失败，本次未扣款，请重新选择套餐下单。',
    expired: '订单已过期，请重新选择套餐下单。',
    cancelled: '订单已取消，可重新下单。'
  };

  var SUCCESS_MESSAGES = {
    paid: '支付成功，额度已到账。',
    pending: '订单尚未完成支付，请回到充值页继续支付。',
    failed: '支付失败，本次未扣款，可重新选择套餐下单。',
    expired: '订单已过期，请重新选择套餐。',
    cancelled: '订单已取消，可重新下单。'
  };

  var PACKAGE_LISTS = { usage: 'listUsage', project: 'listProject', combo: 'listCombo' };

  // 这些状态意味着当前订单不再可支付，只能重新下单。
  function isRestartable(status) {
    return status === 'failed' || status === 'expired' || status === 'cancelled';
  }

  function defaultNavigate(url, replace) {
    if (replace) global.location.replace(url);
    else global.location.assign(url);
  }

  function defaultRandomId() {
    var cryptoObj = global.crypto;
    if (cryptoObj && typeof cryptoObj.randomUUID === 'function') return cryptoObj.randomUUID();
    return 'order-' + Date.now().toString(36) + '-' + Math.random().toString(36).slice(2, 10);
  }

  function formatTime(value) {
    var date = new Date(value);
    if (isNaN(date.getTime())) return value;
    return date.toLocaleString('zh-CN', { hour12: false });
  }

  function createPages(context) {
    var ctx = context || {};
    var doc = ctx.document || global.document;
    var locate = ctx.location || global.location;
    var client = ctx.client;
    var navigate = ctx.navigate || defaultNavigate;
    var hist = ctx.history || global.history || null;
    var deepLink = ctx.deepLink || api.buildReturnDeepLink;
    var newIdempotencyKey = ctx.idempotencyKey || defaultRandomId;

    var order = null;
    var busy = false;
    var loginBound = false;
    var successOrderId = '';
    var idempotencyKeys = {};

    function node(id) {
      return doc.getElementById(id);
    }

    function el(id) {
      var target = node(id);
      if (!target) throw new Error('页面缺少元素 #' + id);
      return target;
    }

    function bind(id, handler) {
      var target = node(id);
      if (target) target.addEventListener('click', handler);
    }

    function setText(id, value) {
      var target = node(id);
      if (target) target.textContent = value;
    }

    function toggle(id, hidden) {
      var target = node(id);
      if (target) target.hidden = hidden;
    }

    function setError(id, message) {
      var target = node(id);
      if (!target) return;
      target.textContent = message || '';
      target.hidden = !message;
    }

    function setDisabled(id, disabled) {
      var target = node(id);
      if (target) target.disabled = disabled;
    }

    function messageFor(error) {
      if (error && error.name === 'ApiError' && error.message) return error.message;
      return '操作失败，请稍后重试。';
    }

    function isUnauthorized(error) {
      return Boolean(error && error.status === 401);
    }

    function setPayButtonsDisabled(disabled) {
      setDisabled('paySuccess', disabled);
      setDisabled('payFailure', disabled);
      setDisabled('payExpire', disabled);
    }

    function showSessionGate(message) {
      setText('sessionMessage', message || '登录状态已失效，请回到 QidiWork 重新进入充值页。');
      toggle('sessionGate', false);
      toggle('packagesSection', true);
      toggle('mockPay', true);
      setPayButtonsDisabled(true);
    }

    // ---------- 首页 / 套餐页 ----------

    function initIndex() {
      bind('refreshWallet', loadWallet);
      bind('retryPackages', loadPackages);
      bind('paySuccess', function () { return confirmPayment('success'); });
      bind('payFailure', function () { return confirmPayment('fail'); });
      bind('payExpire', function () { return confirmPayment('expire'); });
      bind('refreshOrder', refreshOrder);
      bind('newOrder', resetOrder);
      return Promise.all([loadWallet(), loadPackages()]);
    }

    function loadWallet() {
      setError('walletError', '');
      setText('walletUpdated', '正在刷新额度…');
      setDisabled('refreshWallet', true);
      return client.getWallet().then(function (payload) {
        var wallet = api.parseWallet(payload);
        setText('usageCredits', api.formatCredits(wallet.usage_credits));
        setText('projectCredits', api.formatCredits(wallet.project_credits));
        setText('walletUpdated', wallet.updated_at ? '额度更新于 ' + formatTime(wallet.updated_at) : '已获取当前账号额度');
      }).catch(function (error) {
        setText('walletUpdated', '');
        setError('walletError', messageFor(error));
        if (isUnauthorized(error)) showSessionGate(messageFor(error));
      }).then(function () {
        setDisabled('refreshWallet', false);
      });
    }

    function loadPackages() {
      setError('packagesError', '');
      toggle('retryPackages', true);
      setText('packagesHint', '正在加载套餐…');
      setDisabled('retryPackages', true);
      return client.getPackages().then(function (payload) {
        var packages = api.parsePackages(payload);
        renderPackages(packages);
        setText('packagesHint', '共 ' + packages.length + ' 个套餐；沙箱环境不会产生真实扣款。');
      }).catch(function (error) {
        setText('packagesHint', '');
        setError('packagesError', messageFor(error));
        toggle('retryPackages', false);
        if (isUnauthorized(error)) showSessionGate(messageFor(error));
      }).then(function () {
        setDisabled('retryPackages', false);
      });
    }

    function renderPackages(packages) {
      var groups = { usage: [], project: [], combo: [] };
      packages.forEach(function (pkg) { groups[pkg.kind].push(pkg); });
      Object.keys(PACKAGE_LISTS).forEach(function (kind) {
        var list = el(PACKAGE_LISTS[kind]);
        list.replaceChildren();
        groups[kind].forEach(function (pkg) {
          list.appendChild(createPackageCard(pkg));
        });
      });
    }

    function createPackageCard(pkg) {
      var card = doc.createElement('article');
      card.className = 'package';
      card.dataset.kind = pkg.kind;
      card.dataset.packageId = pkg.id;

      var title = doc.createElement('h4');
      title.textContent = pkg.name;
      card.appendChild(title);

      var price = doc.createElement('p');
      price.className = 'price';
      price.textContent = api.formatPrice(pkg.amount_cents, pkg.currency);
      card.appendChild(price);

      var credits = doc.createElement('p');
      credits.className = 'package-credits';
      credits.textContent = api.describeCredits(pkg);
      card.appendChild(credits);

      var description = doc.createElement('p');
      description.className = 'package-desc';
      description.textContent = pkg.description || api.PACKAGE_KINDS[pkg.kind];
      card.appendChild(description);

      var button = doc.createElement('button');
      button.type = 'button';
      button.className = 'button primary';
      button.textContent = '立即购买';
      button.addEventListener('click', function () { return createOrder(pkg, button); });
      card.appendChild(button);

      return card;
    }

    function createOrder(pkg, button) {
      if (busy) return Promise.resolve(null);
      busy = true;
      if (button) button.disabled = true;
      setError('orderError', '');
      toggle('orderPanel', false);
      setText('orderMessage', '正在创建订单…');
      // 网络抖动重试复用同一幂等键，避免同一套餐重复下单；成功后立即换新键。
      if (!idempotencyKeys[pkg.id]) idempotencyKeys[pkg.id] = newIdempotencyKey();
      return client.createOrder(pkg.id, idempotencyKeys[pkg.id]).then(function (payload) {
        delete idempotencyKeys[pkg.id];
        var next = api.parseOrder(payload);
        renderOrder(next);
        if (next.status === 'paid') return loadWallet();
        return null;
      }).catch(handleOrderError).then(function (result) {
        busy = false;
        if (button) button.disabled = false;
        return result;
      });
    }

    function renderOrder(value) {
      order = value;
      toggle('orderPanel', false);
      setText('orderNo', value.order_no);
      setText('orderAmount', api.formatPrice(value.amount_cents, value.currency));
      setText('orderCredits', value.credits ? '本单到账：' + api.describeCredits(value.credits) : '到账额度以下单套餐为准');
      setText('orderMessage', ORDER_MESSAGES[value.status] || '');

      var pill = el('orderStatus');
      pill.textContent = api.orderStatusLabel(value.status);
      pill.dataset.state = value.status;

      var payable = value.status === 'pending';
      toggle('mockPay', !payable);
      toggle('refreshOrder', value.status !== 'pending');
      toggle('newOrder', !isRestartable(value.status));

      var success = node('goSuccess');
      if (success) {
        if (value.status === 'paid') {
          success.hidden = false;
          success.setAttribute('href', '/success?order_id=' + encodeURIComponent(value.id));
        } else {
          success.hidden = true;
          success.removeAttribute('href');
        }
      }
    }

    function confirmPayment(outcome) {
      if (busy) return Promise.resolve(null);
      if (!order) {
        setError('orderError', '请先选择套餐创建订单。');
        return Promise.resolve(null);
      }
      busy = true;
      setError('orderError', '');
      setPayButtonsDisabled(true);
      setText('orderMessage', '正在提交支付结果…');
      return client.confirmMockPayment(order.id, outcome).then(function () {
        // confirm 只返回 MockConfirmResponse，必须再查订单拿最新状态与额度。
        return client.getOrder(order.id);
      }).then(function (payload) {
        var next = api.parseOrder(payload);
        renderOrder(next);
        if (next.status === 'paid') return loadWallet();
        return null;
      }).catch(handleOrderError).then(function (result) {
        busy = false;
        setPayButtonsDisabled(false);
        return result;
      });
    }

    function refreshOrder() {
      if (busy || !order) {
        if (!order) setError('orderError', '当前没有进行中的订单，请先选择套餐。');
        return Promise.resolve(null);
      }
      busy = true;
      setError('orderError', '');
      setText('orderMessage', '正在刷新订单状态…');
      return client.getOrder(order.id).then(function (payload) {
        var next = api.parseOrder(payload);
        renderOrder(next);
        if (next.status === 'paid') return loadWallet();
        return null;
      }).catch(handleOrderError).then(function (result) {
        busy = false;
        return result;
      });
    }

    function resetOrder() {
      order = null;
      toggle('orderPanel', true);
      toggle('mockPay', true);
      toggle('refreshOrder', true);
      toggle('newOrder', true);
      toggle('goSuccess', true);
      setText('orderNo', '—');
      setText('orderAmount', '—');
      setText('orderCredits', '');
      setText('orderMessage', '');
      setError('orderError', '');
      var pill = node('orderStatus');
      if (pill) {
        pill.textContent = '待支付';
        pill.dataset.state = 'pending';
      }
    }

    function handleOrderError(error) {
      var message = messageFor(error);
      setError('orderError', message);
      setText('orderMessage', '');
      if (isUnauthorized(error)) {
        showSessionGate(message);
        return null;
      }
      if (error && (error.status === 404 || error.status === 410)) {
        toggle('mockPay', true);
        toggle('refreshOrder', !order);
        toggle('newOrder', false);
      } else if (error && error.retryable) {
        toggle('refreshOrder', !order);
      }
      return null;
    }

    // ---------- 登录回调 ----------

    /** 票据已在内存中换过会话,立即从地址栏抹掉 fragment,避免回退/截图泄露。 */
    function clearLoginFragment() {
      var path = typeof locate.pathname === 'string' && locate.pathname ? locate.pathname : '/';
      var search = typeof locate.search === 'string' ? locate.search : '';
      try {
        if (hist && typeof hist.replaceState === 'function') {
          hist.replaceState(null, '', path + search);
          return;
        }
      } catch (error) {
        /* replaceState 受限时退化为清空 hash,不影响后续跳转 */
      }
      try {
        locate.hash = '';
      } catch (error) {
        /* ignore */
      }
    }

    function initLogin() {
      if (!loginBound) {
        bind('loginRetry', initLogin);
        loginBound = true;
      }
      // 票据只从 fragment 读取:query 版本属于历史链接,不再支持,
      // 以免票据进入服务器日志。
      var ticket = api.parseLoginTicket(locate.hash);
      setError('loginError', '');
      toggle('loginRetry', true);
      toggle('loginSpinner', false);
      if (!ticket) {
        toggle('loginSpinner', true);
        failLogin('登录链接缺少 ticket 参数，请回到 QidiWork 重新打开充值页。', false);
        return Promise.resolve(null);
      }
      setText('loginStatus', '正在校验登录票据…');
      return client.exchangeTicket(ticket).then(function () {
        toggle('loginSpinner', true);
        setText('loginStatus', '登录成功，正在进入充值页…');
        clearLoginFragment();
        navigate('/', true);
        return null;
      }).catch(function (error) {
        toggle('loginSpinner', true);
        setText('loginStatus', '');
        var retryable = error && error.status !== 401 && error.status !== 409 && error.status !== 410;
        failLogin(loginMessageFor(error), retryable);
        return null;
      });
    }

    function loginMessageFor(error) {
      if (error && (error.status === 401 || error.status === 409 || error.status === 410)) {
        return '登录票据无效、已使用或已过期，请回到 QidiWork 重新进入充值页。';
      }
      return messageFor(error);
    }

    function failLogin(message, retryable) {
      setError('loginError', message);
      toggle('loginRetry', !retryable);
    }

    // ---------- 支付结果页 ----------

    function initSuccess() {
      bind('retryOrderLoad', loadSuccessOrder);
      successOrderId = new URLSearchParams(locate.search || '').get('order_id') || '';

      var link = deepLink(successOrderId);
      var back = node('backToApp');
      if (back) {
        back.setAttribute('href', link || api.RETURN_DEEPLINK_BASE);
        if (link) back.removeAttribute('aria-disabled');
        else back.setAttribute('aria-disabled', 'true');
      }

      if (!successOrderId) {
        failSuccess('缺少订单号，无法查询支付结果，请从充值页重新发起。', false);
        return Promise.resolve(null);
      }
      if (!api.isValidOrderId(successOrderId)) {
        failSuccess('订单号格式不正确，无法查询支付结果。', false);
        return Promise.resolve(null);
      }
      return loadSuccessOrder();
    }

    function loadSuccessOrder() {
      if (!successOrderId) return Promise.resolve(null);
      setError('successError', '');
      toggle('retryOrderLoad', true);
      setText('successMessage', '正在查询订单…');
      return client.getOrder(successOrderId).then(function (payload) {
        renderSuccess(api.parseOrder(payload));
        return null;
      }).catch(function (error) {
        // 401 重试无意义，引导回 App；只有瞬时错误才给重试按钮。
        failSuccess(messageFor(error), Boolean(error && error.retryable));
        return null;
      });
    }

    function renderSuccess(value) {
      var pill = el('successStatus');
      pill.textContent = api.orderStatusLabel(value.status);
      pill.dataset.state = value.status;

      setText('successOrderNo', value.order_no);
      setText('successAmount', api.formatPrice(value.amount_cents, value.currency));
      setText('successMessage', SUCCESS_MESSAGES[value.status] || '');

      var credited = value.status === 'paid';
      toggle('successCredits', !credited);
      if (credited) {
        setText('successUsage', value.credits ? api.formatCredits(value.credits.usage_credits) : '以 App 显示为准');
        setText('successProject', value.credits ? api.formatCredits(value.credits.project_credits) : '以 App 显示为准');
      }

      var restartable = value.status === 'failed' || value.status === 'expired' || value.status === 'cancelled';
      toggle('newOrderLink', !restartable);
      toggle('retryOrderLoad', value.status !== 'pending');
      setError('successError', '');
    }

    function failSuccess(message, retryable) {
      setError('successError', message);
      setText('successMessage', '');
      toggle('successCredits', true);
      toggle('retryOrderLoad', !retryable);
      toggle('newOrderLink', true);
      var pill = node('successStatus');
      if (pill) {
        pill.textContent = retryable ? '查询失败' : '无法查询';
        pill.dataset.state = 'failed';
      }
    }

    return {
      initIndex: initIndex,
      initLogin: initLogin,
      initSuccess: initSuccess,
      loadWallet: loadWallet,
      loadPackages: loadPackages,
      createOrder: createOrder,
      confirmPayment: confirmPayment,
      refreshOrder: refreshOrder,
      resetOrder: resetOrder
    };
  }

  function boot() {
    if (!api || !global.document) return;
    var doc = global.document;
    var page = doc.body && doc.body.dataset ? doc.body.dataset.page : '';
    if (!page) return;
    var pages = createPages({ document: doc, location: global.location, client: api.createClient() });
    if (page === 'index') pages.initIndex();
    else if (page === 'login') pages.initLogin();
    else if (page === 'success') pages.initSuccess();
  }

  global.QidiPay = { createPages: createPages };

  if (typeof document !== 'undefined') {
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', boot);
    else boot();
  }
})(window);