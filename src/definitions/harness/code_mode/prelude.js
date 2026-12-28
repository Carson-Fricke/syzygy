// The helpers and tools `exec` documents, installed on a script's global
// object before it runs. `host` holds the functions script.rs provides and
// `catalog` the nested tools. Errors are thrown as plain strings with
// Codex's wording (openai/codex rust-v0.179.0, codex-rs/code-mode-runtime,
// Apache-2.0). Returns the function that runs a timeout once it is due.
(host, catalog) => {
  "use strict";
  for (const name of ["console", "Atomics", "SharedArrayBuffer", "WebAssembly"]) {
    delete globalThis[name];
  }
  const { parse, stringify } = JSON;
  const timeouts = new Map();
  let lastTimeout = 0;

  const shown = value => {
    const plain = value === null || !["object", "function", "symbol"].includes(typeof value);
    return ((plain ? undefined : stringify(value)) ?? String(value)).toWellFormed();
  };

  const IMAGE =
    "image expects a non-empty image URL string, an object with image_url and optional detail, or a raw MCP image block";
  const imageUrl = value => {
    if (typeof value === "string") return value;
    if (typeof value !== "object" || value === null || Array.isArray(value)) throw IMAGE;
    const { image_url: url, type, data } = value;
    if (url !== undefined) {
      if (typeof url !== "string") throw IMAGE;
      return url;
    }
    if (typeof type !== "string") throw IMAGE;
    if (type !== "image") throw `image only accepts MCP image blocks, got "${type}"`;
    if (typeof data !== "string" || !data) throw "image expected MCP image data";
    const mime = value.mimeType ?? value.mime_type;
    return data.startsWith("data:")
      ? data
      : `data:${mime || "application/octet-stream"};base64,${data}`;
  };

  const pending = new Map();
  const tools = {};
  for (const { global, name, freeform } of catalog) {
    tools[global] = async input => {
      const json = stringify(input);
      if (freeform && !json?.startsWith('"')) throw `tool \`${name}\` expects a string input`;
      if (!freeform && json !== undefined && !json.startsWith("{")) {
        throw `tool \`${name}\` expects a JSON object for arguments`;
      }
      const id = host.call(name, json ?? "{}");
      return new Promise((resolve, reject) => pending.set(id, {resolve, reject}));
    };
  }

  Object.assign(globalThis, {
    tools,
    ALL_TOOLS: catalog.map(({ global, description }) => ({ name: global, description })),
    text(value) {
      host.text(shown(value));
    },
    notify(value) {
      host.notify(shown(value));
    },
    image(value) {
      const url = imageUrl(value);
      if (!url) throw IMAGE;
      host.image(url);
    },
    store(key, value) {
      const json = stringify(value);
      if (json === undefined) {
        throw `Unable to store ${stringify(String(key))}. Only plain serializable objects can be stored.`;
      }
      host.store(String(key), json);
    },
    load(key) {
      const json = host.load(String(key));
      return json === undefined ? undefined : parse(json);
    },
    setTimeout(callback, delay) {
      if (typeof callback !== "function") throw "setTimeout expects a function callback";
      const wait = Math.trunc(Number(delay));
      const id = ++lastTimeout;
      timeouts.set(id, callback);
      host.schedule(id, wait > 0 && wait < Infinity ? wait : 0);
      return id;
    },
    clearTimeout(id) {
      const timeout = Math.trunc(Number(id ?? 0));
      if (timeouts.delete(timeout)) host.clear(timeout);
    },
    yield_control() {
      host.yield();
    },
    exit() {
      host.exit();
    },
  });

  return (id, ok, value) => {
    if (ok !== undefined) {
      const call = pending.get(id);
      pending.delete(id);
      if (ok) call.resolve(value);
      else call.reject(value);
      return;
    }
    const callback = timeouts.get(id);
    timeouts.delete(id);
    callback?.();
  };
}
