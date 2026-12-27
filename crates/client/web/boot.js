const preferences = navigator.languages?.length ? navigator.languages : [navigator.language];
const language = preferences.map(tag => tag.toLowerCase().split("-")[0])
  .find(tag => tag === "ru" || tag === "en") ?? "en";
const ru = language === "ru";
document.documentElement.lang = language;

if (ru) {
  const labels = {
    "#boot-hint": "Загрузка Forge…",
    "#login h1": "Вход в Forge",
    "#login label": "Токен доступа",
    "#login button": "Войти",
    "#files-btn": "Файлы проекта",
    "#files-title": "Файлы",
    "#files-hidden": "Показать скрытые файлы",
    "#files-refresh": "Обновить",
    "#files-close": "Закрыть меню",
    "#files-up": "На уровень выше",
    "#files-zip": "Скачать папку в ZIP",
    "#zip-source strong": "Исходные файлы",
    "#zip-source span": "Без .git и файлов из .gitignore. Остальные скрытые файлы попадут в архив.",
    "#zip-full strong": "Вся директория",
    "#zip-full span": "Включая скрытые и игнорируемые файлы. В архив могут попасть секреты и кэш сборки.",
    "#files-more": "Загрузить ещё",
    "#drawer-btn": "Проекты и сессии",
    "#messages": "История сессии",
    ".welcome p": "Выберите проект или создайте новый, чтобы начать работу.",
    "#open-projects": "Открыть проекты",
    "#jump": "К последнему сообщению",
    "#slash-palette": "Команды",
    "#attach-btn": "Вложить файл",
    "#input": "Сообщение",
    "#send-btn": "Отправить",
    "#drawer-title": "Проекты",
    "#drawer-close": "Закрыть меню",
    "#new-project": "Название проекта",
    "#new-project-add": "Создать проект",
    "#drawer section:last-of-type h2": "Недавние сессии",
    "#logout-btn": "Выйти"
  };
  for (const [selector, value] of Object.entries(labels)) {
    const node = document.querySelector(selector);
    if (node.hasAttribute("aria-label")) node.setAttribute("aria-label", value);
    else node.textContent = value;
  }
  document.getElementById("input").placeholder = labels["#input"];
  document.getElementById("new-project").placeholder = "Новый проект";
  const hint = document.querySelector(".empty-hint span");
  hint.firstChild.data = "Опишите задачу или введите ";
  hint.lastChild.data = " для выбора команды";
}

const fileTimeout = 120000;
const readError = ru ? "Ошибка чтения файла" : "Could not read the file";
const documentError = ru ? "Не удалось обработать документ" : "Could not process the document";

window.forgeCardIndex = (row, card) => Array.prototype.indexOf.call(row.children, card);

window.forgeReadFile = (file, signal) => new Promise((resolve, reject) => {
  if (signal.aborted) return reject(signal.reason);
  const reader = new FileReader();
  const abort = () => reader.abort();
  const timer = setTimeout(abort, fileTimeout);
  const cleanup = () => {
    clearTimeout(timer);
    signal.removeEventListener("abort", abort);
  };
  signal.addEventListener("abort", abort, { once: true });
  reader.onloadend = () => {
    cleanup();
    if (reader.result?.byteLength === file.size) resolve(new Uint8Array(reader.result));
    else reject(readError);
  };
  try {
    reader.readAsArrayBuffer(file);
  } catch {
    cleanup();
    reject(readError);
  }
});

const documentPools = new WeakMap();

function idleWorkers(signal) {
  let pool = documentPools.get(signal);
  if (!pool) {
    pool = [];
    documentPools.set(signal, pool);
    signal.addEventListener("abort", () => {
      for (const worker of pool) worker.terminate();
      documentPools.delete(signal);
    }, { once: true });
  }
  return pool;
}

window.forgeExtractDocument = (file, kind, signal, limit, exclusive) => new Promise((resolve, reject) => {
  if (signal?.aborted) return reject(signal.reason);
  const pool = signal && idleWorkers(signal);
  if (exclusive && pool) {
    while (pool.length) pool.pop().terminate();
  }
  let worker;
  try {
    worker = pool?.pop() ?? new Worker("/pkg/document-worker.js", { type: "module" });
  } catch {
    return reject(documentError);
  }
  const abort = () => finish(signal.reason || "Aborted");
  const finish = (error, text, reusable = false) => {
    if (timer === null) return;
    clearTimeout(timer);
    timer = null;
    signal?.removeEventListener("abort", abort);
    worker.onmessage = worker.onerror = worker.onmessageerror = null;
    if (pool && !exclusive && reusable && !error) pool.push(worker);
    else worker.terminate();
    if (error) reject(error);
    else resolve(text);
  };
  let timer = setTimeout(() => finish(ru ? "Превышено время обработки документа" : "Document processing timed out"), fileTimeout);
  signal?.addEventListener("abort", abort, { once: true });
  worker.onmessage = ({ data }) => {
    if (typeof data?.error === "string" && data.error) finish(data.error);
    else if (typeof data?.text === "string") finish(null, data.text, data.reusable === true);
    else finish(documentError);
  };
  worker.onerror = worker.onmessageerror = () => finish(documentError);
  try {
    worker.postMessage({ file, kind, ru, limit, exclusive });
  } catch {
    finish(documentError);
  }
});

const disableFade = matchMedia("(prefers-reduced-motion: reduce), (forced-colors: active)");
const highlights = globalThis.Highlight && globalThis.StaticRange && globalThis.CSS?.highlights;
const fadeDuration = 100;
const fadeLevels = 6;
const fadeSteps = [];

class TextFade {
  active = [];
  last = 0;
  slow = 0;
  resume = 0;

  clear() {
    for (const item of this.active) fadeSteps[item.step].delete(item.range);
    this.active.length = 0;
    this.slow = 0;
  }

  frame(now, text, offset) {
    if (!highlights || now < this.resume) return false;
    if (disableFade.matches || document.hidden) {
      this.clear();
      return false;
    }
    const active = this.active;
    const gap = now - this.last;
    this.last = now;
    if (!active.length) this.slow = 0;
    else if (gap > 25) this.slow++;
    else this.slow = Math.max(0, this.slow - 0.125);
    if (this.slow >= 4) {
      this.clear();
      this.resume = now + 2000;
      return false;
    }
    while (active.length) {
      const {time, range, step} = active[0];
      if (now - time < fadeDuration && range.startContainer.isConnected && active.length < 12) break;
      fadeSteps[step].delete(range);
      active.shift();
    }
    for (const item of active) {
      const step = Math.floor((now - item.time) * fadeLevels / fadeDuration);
      if (step !== item.step) {
        fadeSteps[item.step].delete(item.range);
        fadeSteps[step].add(item.range);
        item.step = step;
      }
    }
    if (text && text.parentElement?.localName === "p" && text.isConnected) {
      const endOffset = text.length;
      if (endOffset > offset && endOffset - offset <= 512) {
        if (!fadeSteps.length) {
          for (let i = 0; i < fadeLevels; i++) {
            const level = new Highlight();
            highlights.set("forge-" + i, level);
            fadeSteps.push(level);
          }
        }
        const range = new StaticRange({startContainer: text, startOffset: offset, endContainer: text, endOffset});
        fadeSteps[0].add(range);
        active.push({time: now, range, step: 0});
      }
    }
    return active.length > 0;
  }
}

window.forgeTextFade = () => new TextFade();

const logoutKey = "forge.logout";
let signedOut = false;
let onLogout = () => { signedOut = true; };
try {
  const channel = new BroadcastChannel(logoutKey);
  channel.onmessage = () => onLogout();
  window.forgeBroadcastLogout = () => channel.postMessage(null);
} catch {
  addEventListener("storage", event => {
    if (event.key === logoutKey && event.newValue !== null) onLogout();
  });
  window.forgeBroadcastLogout = () => {
    try {
      localStorage.setItem(logoutKey, "1");
      localStorage.removeItem(logoutKey);
    } catch {}
  };
}

const loader = document.getElementById("wasm");

async function stylesReady() {
  const style = document.querySelector('link[rel="stylesheet"]');
  if (!style.sheet && document.readyState !== "complete") {
    await new Promise(resolve => addEventListener("load", resolve, {once: true}));
  }
  if (!style.sheet?.cssRules.length) throw new Error("CSS");
}

async function bootstrap(controller) {
  const timer = setTimeout(() => controller.abort(), 15000);
  try {
    const response = await fetch("/api/bootstrap", {cache: "no-store", signal: controller.signal});
    return response.ok ? await response.arrayBuffer() : "HTTP " + response.status;
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

async function start() {
  let waiting = true;
  const controller = new AbortController();
  const initial = bootstrap(controller).finally(() => { waiting = false; });
  try {
    const [wasm, mod] = await Promise.all([
      loader.pending ?? fetch(loader.dataset.wasm),
      import("/pkg/forge_client.js"),
      stylesReady()
    ]);
    if (!wasm) throw new Error("WASM download failed");
    if (!wasm.ok) throw new Error("WASM HTTP " + wasm.status);
    await mod.default({ module_or_path: wasm });
    const protocol = performance.getEntriesByType("navigation")[0]?.nextHopProtocol;
    mod.start(signedOut ? undefined : initial, waiting, protocol !== "h2" && protocol !== "h3");
    onLogout = mod.on_logout;
  } catch (error) {
    controller.abort();
    throw error;
  }
}

start().catch((e) => {
  const hint = document.getElementById("boot-hint");
  if (hint) {
    hint.classList.add("boot-failed");
    const reason = e?.message || String(e);
    hint.textContent = ru
      ? "Не удалось запустить Forge. Обновите страницу. " + reason
      : "Could not start Forge. Reload the page. " + reason;
  }
}).finally(() => loader.done?.());
