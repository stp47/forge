const translations = new Map([
  ["The file is empty", "файл пуст"],
  ["Document exceeds the attachment limit", "документ превышает бюджет вложений"],
  ["Encrypted PDFs are not supported", "зашифрованные PDF не поддерживаются"],
  ["PDF contains no selectable text", "PDF не содержит текстового слоя (скан?)"],
  ["Unsupported document format", "неподдерживаемый тип документа"],
  ["Could not read the document", "Ошибка чтения документа"]
]);

import init, { DocumentInput, extract } from "/pkg/forge_documents.js";

async function readBytes(blob) {
  const bytes = await blob.arrayBuffer();
  if (bytes.byteLength !== blob.size) throw new Error();
  return new Uint8Array(bytes);
}

async function extractLarge(file, kind, limit) {
  const input = new DocumentInput(file.size);
  const chunk = 2 * 1024 * 1024;
  for (let at = 0; at < file.size; at += chunk) {
    input.append(await readBytes(file.slice(at, at + chunk)));
  }
  return input.finish(kind, limit);
}

self.onmessage = async ({ data: { file, kind, ru, limit, exclusive } }) => {
  try {
    const wasm = await init({ module_or_path: "/pkg/forge_documents_bg.wasm" });
    const text = exclusive
      ? await extractLarge(file, kind, limit)
      : extract(kind, await readBytes(file), limit);
    self.postMessage({ text, reusable: wasm.memory.buffer.byteLength <= 32 * 1024 * 1024 });
  } catch (error) {
    const message = typeof error === "string" && error ? error.slice(0, 512) : "Could not read the document";
    self.postMessage({ error: ru ? translations.get(message) ?? message : message });
  }
};
