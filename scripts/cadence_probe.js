(() => {
  if (window.__perf) return;
  const perf = {
    on: false, t0: 0, n: 0, target: null, streaming: false, finish: null,
    chunks: [], frames: [], tasks: [],
  };
  window.__perf = perf;
  const orig = window.fetch;
  window.fetch = function (...args) {
    return orig.apply(this, args).then((res) => {
      const ct = res.headers.get('content-type') || '';
      if (!ct.includes('text/event-stream') || !res.body) return res;
      const reader = res.body.getReader();
      const tap = new ReadableStream({
        pull(controller) {
          return reader.read().then((r) => {
            if (r.done) { controller.close(); return; }
            if (perf.on) perf.chunks.push([performance.now(), r.value]);
            controller.enqueue(r.value);
          });
        },
        cancel(reason) { return reader.cancel(reason); },
      });
      return new Response(tap, {
        status: res.status, statusText: res.statusText, headers: res.headers,
      });
    });
  };
  function arrivals() {
    const decoder = new TextDecoder();
    const events = [];
    let pending = "", length = 0;
    for (const [at, bytes] of perf.chunks) {
      const lines = (pending + decoder.decode(bytes, {stream:true})).split("\n");
      pending = lines.pop();
      for (const line of lines) {
        if (!line.startsWith("data:")) continue;
        const {kind} = JSON.parse(line.slice(5));
        if (kind?.type !== "message_delta" || !kind.text) continue;
        length += kind.text.replace(/\s/g,"").length;
        if (length) events.push([at, length]);
      }
    }
    return events;
  }
  const grab = () => {
    if (perf.target) return;
    const all = document.querySelectorAll('#messages .msg.assistant');
    if (all.length > perf.n && all[perf.n].textContent.trim()) {
      perf.target = all[perf.n];
      perf.firstText = performance.now();
      perf.mo.disconnect();
      perf.streaming = perf.target.classList.contains('streaming');
    }
  };
  perf.start = () => {
    perf.chunks = []; perf.frames = []; perf.tasks = []; perf.finish = null;
    perf.target = null; perf.firstText = null; perf.streaming = false;
    perf.n = document.querySelectorAll('#messages .msg.assistant').length;
    perf.t0 = performance.now();
    perf.on = true;
    perf.mo = new MutationObserver(grab);
    perf.mo.observe(document.getElementById('transcript'), {childList:true, characterData:true, subtree:true});
    try {
      perf.po = new PerformanceObserver((list) => {
        for (const e of list.getEntries()) perf.tasks.push([e.startTime, e.duration]);
      });
      perf.po.observe({ entryTypes: ['longtask'] });
    } catch (e) {}
    const tick = () => {
      if (!perf.on) return;
      const ts = performance.now();
      grab();
      const m = perf.target;
      const live = m ? m.classList.contains('streaming') : null;
      if (live) perf.streaming = true;
      if (live === false && perf.streaming && perf.finish === null) perf.finish = ts;
      perf.frames.push([
        ts,
        m ? m.textContent.replace(/\s/g,"").length : 0,
        live,
        m ? Math.round(m.getBoundingClientRect().height * 10) / 10 : 0,
      ]);
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  };
  perf.read = () => {
    perf.on = false;
    if (perf.mo) perf.mo.disconnect();
    if (perf.po) perf.po.disconnect();
    const chunks = arrivals();
    perf.chunks = [];
    return {
      t0: perf.t0, firstText: perf.firstText, finish: perf.finish, chunks, frames: perf.frames,
      tasks: perf.tasks.filter((t) => t[0] >= perf.t0),
    };
  };
})();
