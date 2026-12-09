/* Rux 主页交互:代码复制 / 截图灯箱 / 回到顶部 / 阅读进度 / 滚动显现 / 数字滚动 */
(function () {
  'use strict';

  var reduced = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;

  // 代码块复制按钮
  document.querySelectorAll('pre').forEach(function (pre) {
    var btn = document.createElement('button');
    btn.className = 'copy-btn';
    btn.textContent = '复制';
    btn.addEventListener('click', function () {
      var code = pre.querySelector('code');
      if (!code) return;
      navigator.clipboard.writeText(code.innerText).then(function () {
        btn.textContent = '已复制 ✓';
        setTimeout(function () { btn.textContent = '复制'; }, 1600);
      });
    });
    pre.appendChild(btn);
  });

  // 截图灯箱
  var lb = document.createElement('div');
  lb.id = 'lightbox';
  var img = document.createElement('img');
  lb.appendChild(img);
  document.body.appendChild(lb);
  document.querySelectorAll('.shot img, .gallery img').forEach(function (el) {
    el.addEventListener('click', function () {
      img.src = el.getAttribute('data-full') || el.src;
      lb.classList.add('on');
    });
  });
  lb.addEventListener('click', function () { lb.classList.remove('on'); });
  document.addEventListener('keydown', function (e) {
    if (e.key === 'Escape') lb.classList.remove('on');
  });

  // 回到顶部
  var top = document.createElement('button');
  top.id = 'toTop';
  top.textContent = '↑';
  top.title = '回到顶部';
  top.addEventListener('click', function () {
    window.scrollTo({ top: 0, behavior: reduced ? 'auto' : 'smooth' });
  });
  document.body.appendChild(top);
  window.addEventListener('scroll', function () {
    top.classList.toggle('on', window.scrollY > 600);
  }, { passive: true });

  // 阅读进度条(scroll-progress-timeline)
  var pbar = document.createElement('div');
  pbar.id = 'pbar';
  document.body.appendChild(pbar);
  var ticking = false;
  window.addEventListener('scroll', function () {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(function () {
      var h = document.documentElement.scrollHeight - window.innerHeight;
      pbar.style.width = (h > 0 ? (window.scrollY / h) * 100 : 0) + '%';
      ticking = false;
    });
  }, { passive: true });


  /* 文档侧栏分组:按 .grp 包裹为 .gwrap 容器
     桌面端 CSS display:contents,布局不变;移动端(≤1020px)可折叠,当前组默认展开 */
  document.querySelectorAll('.doc-side').forEach(function (aside) {
    if (aside.dataset.grouped) return;
    aside.dataset.grouped = '1';
    var children = Array.prototype.slice.call(aside.childNodes);
    var wrap = null;
    var groups = [];
    children.forEach(function (node) {
      if (node.nodeType === 1 && node.classList.contains('grp')) {
        wrap = document.createElement('div');
        wrap.className = 'gwrap';
        aside.insertBefore(wrap, node);
        wrap.appendChild(node);
        groups.push(wrap);
      } else if (wrap && (node.nodeType === 1 || (node.nodeType === 3 && node.textContent.trim()))) {
        wrap.appendChild(node);
      }
    });
    groups.forEach(function (g) {
      var hasCurrent = !!g.querySelector('a.on');
      if (!hasCurrent) g.classList.add('folded');
      var head = g.querySelector('.grp');
      if (head) {
        head.addEventListener('click', function () { g.classList.toggle('folded'); });
      }
    });
  });

  // 滚动显现 + 数字滚动(animation-on-scroll 模式,once=true)
  if (!('IntersectionObserver' in window) || reduced) return;

  var SELECTOR = '.sec-head, .card, .stat, .shot, .tl-item, .tbl-wrap, .callout, details.family';
  var targets = document.querySelectorAll(SELECTOR);
  targets.forEach(function (el) { el.classList.add('rv'); });

  var batch = [];
  function flush() {
    batch.forEach(function (el, i) {
      el.style.setProperty('--d', Math.min(i * 60, 360) + 'ms');
      el.classList.add('in');
      if (el.classList.contains('stat')) countUp(el.querySelector('.v'));
    });
    batch = [];
  }

  function countUp(el) {
    if (!el || el.dataset.counted) return;
    el.dataset.counted = '1';
    var node = el.firstChild;
    if (!node || node.nodeType !== 3) return;
    var m = node.textContent.match(/^(\d+)([\s\S]*)$/);
    if (!m) return;
    var target = parseInt(m[1], 10);
    var rest = m[2];
    var t0 = performance.now(), dur = 900;
    (function tick(t) {
      var p = Math.min(1, (t - t0) / dur);
      var e = 1 - Math.pow(1 - p, 3);
      node.textContent = Math.round(target * e) + rest;
      if (p < 1) requestAnimationFrame(tick);
      else node.textContent = target + rest;
    })(t0);
  }

  var io = new IntersectionObserver(function (entries) {
    entries.forEach(function (entry) {
      if (!entry.isIntersecting) return;
      io.unobserve(entry.target);
      batch.push(entry.target);
    });
    if (batch.length) requestAnimationFrame(flush);
  }, { threshold: 0.15, rootMargin: '0px 0px -8% 0px' });
  targets.forEach(function (el) { io.observe(el); });

  // 终端光束:仅可见时常驻(离屏即停,不持续动画)
  var term = document.querySelector('.terminal');
  if (term && 'IntersectionObserver' in window) {
    var tio = new IntersectionObserver(function (entries) {
      entries.forEach(function (en) { term.classList.toggle('live', en.isIntersecting); });
    }, { threshold: 0.1 });
    tio.observe(term);
  }

  // 开机短片:临近视口时开始加载(preload="none",给慢速链路留出下载时间),
  // 进入视口后播放一次;播完停在最后一帧,暂停和进度条由读者用控制条操作。
  // 系统要求减少动效时不自动播放。
  document.querySelectorAll('video.clip').forEach(function (v) {
    if (reduced || !('IntersectionObserver' in window)) {
      v.removeAttribute('autoplay');
      v.setAttribute('controls', '');
      v.preload = 'metadata';
      return;
    }
    var loaded = false;
    function ensureLoaded() {
      if (loaded) return;
      loaded = true;
      v.load();
    }
    var near = new IntersectionObserver(function (entries) {
      if (!entries.some(function (en) { return en.isIntersecting; })) return;
      near.disconnect();
      ensureLoaded();
    }, { rootMargin: '900px' });
    var seen = new IntersectionObserver(function (entries) {
      if (!entries.some(function (en) { return en.isIntersecting; })) return;
      seen.disconnect();
      ensureLoaded();
      // 读者已经按过播放或暂停的,不再替他开始
      if (!v.paused || v.currentTime > 0) return;
      var playing = v.play();
      if (playing && playing.catch) playing.catch(function () {});
    }, { threshold: 0.35 });
    near.observe(v);
    seen.observe(v);
  });
})();
