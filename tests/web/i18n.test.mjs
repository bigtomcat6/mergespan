// SPDX-License-Identifier: AGPL-3.0-only
import { test } from "node:test";
import assert from "node:assert/strict";

const moduleUrl = new URL("../../web/js/i18n.js", import.meta.url).href;
let caseId = 0;

async function loadI18n({ stored = null, languages = [], language = null, document = null, storage } = {}) {
  const saved = {
    localStorage: Object.getOwnPropertyDescriptor(globalThis, "localStorage"),
    navigator: Object.getOwnPropertyDescriptor(globalThis, "navigator"),
    document: Object.getOwnPropertyDescriptor(globalThis, "document"),
  };
  const values = new Map();
  const localStorage =
    storage ??
    {
      getItem(key) {
        if (stored !== null && key === "mergespan.locale") return stored;
        return values.get(key) ?? null;
      },
      setItem(key, value) {
        values.set(key, String(value));
      },
    };
  const navigator = {
    languages,
    ...(language === null ? {} : { language }),
  };
  Object.defineProperty(globalThis, "localStorage", {
    value: localStorage,
    configurable: true,
    writable: true,
  });
  Object.defineProperty(globalThis, "navigator", {
    value: navigator,
    configurable: true,
    writable: true,
  });
  if (document) {
    Object.defineProperty(globalThis, "document", {
      value: document,
      configurable: true,
      writable: true,
    });
  } else {
    delete globalThis.document;
  }
  try {
    const module = await import(`${moduleUrl}?case=${++caseId}`);
    return {
      ...module,
      storage: localStorage,
      cleanup() {
        for (const [name, descriptor] of Object.entries(saved)) {
          if (descriptor) Object.defineProperty(globalThis, name, descriptor);
          else delete globalThis[name];
        }
      },
    };
  } catch (error) {
    for (const [name, descriptor] of Object.entries(saved)) {
      if (descriptor) Object.defineProperty(globalThis, name, descriptor);
      else delete globalThis[name];
    }
    throw error;
  }
}

test("explicit stored locale wins and updates the document language", async () => {
  const document = { documentElement: { lang: "" } };
  const i18n = await loadI18n({
    stored: "zh-CN",
    languages: ["en-US"],
    document,
  });
  try {
    assert.equal(i18n.getLocale(), "zh-CN");
    assert.equal(document.documentElement.lang, "zh-CN");
  } finally {
    i18n.cleanup();
  }
});

test("first supported browser language decides the locale", async () => {
  const zh = await loadI18n({ languages: ["fr-FR", "zh-TW", "en-US"] });
  try {
    assert.equal(zh.getLocale(), "zh-CN");
  } finally {
    zh.cleanup();
  }
  const en = await loadI18n({ languages: ["fr-FR", "de-DE"] });
  try {
    assert.equal(en.getLocale(), "en");
  } finally {
    en.cleanup();
  }
  const fallback = await loadI18n({ languages: [], language: "en-GB" });
  try {
    assert.equal(fallback.getLocale(), "en");
  } finally {
    fallback.cleanup();
  }
  const noNavigator = await loadI18n();
  try {
    assert.equal(noNavigator.getLocale(), "en");
  } finally {
    noNavigator.cleanup();
  }
});

test("storage failures never crash locale reads or writes", async () => {
  const document = { documentElement: { lang: "" } };
  const throwing = {
    getItem() {
      throw new Error("blocked");
    },
    setItem() {
      throw new Error("blocked");
    },
  };
  const i18n = await loadI18n({
    storage: throwing,
    languages: ["zh-CN"],
    document,
  });
  try {
    assert.equal(i18n.getLocale(), "zh-CN");
    assert.equal(i18n.setLocale("en"), "en");
    assert.equal(document.documentElement.lang, "en");
  } finally {
    i18n.cleanup();
  }
});

test("setLocale persists an explicit supported preference", async () => {
  const document = { documentElement: { lang: "" } };
  const i18n = await loadI18n({ languages: ["en-US"], document });
  try {
    i18n.setLocale("zh-CN");
    assert.equal(i18n.getLocale(), "zh-CN");
    assert.equal(i18n.storage.getItem("mergespan.locale"), "zh-CN");
    assert.equal(document.documentElement.lang, "zh-CN");
    i18n.setLocale("fr");
    assert.equal(i18n.getLocale(), "en");
    assert.equal(i18n.storage.getItem("mergespan.locale"), "en");
    assert.equal(document.documentElement.lang, "en");
  } finally {
    i18n.cleanup();
  }
});

test("translator selects the active locale and interpolates plain named values", async () => {
  const i18n = await loadI18n({ languages: ["en-US"] });
  try {
    const t = i18n.createTranslator({
      greeting: ["Hello {name}", "你好 {name}"],
      plain: ["Plain text", "纯文本"],
      englishOnly: ["Only English"],
      markup: ["Received {value}", "收到 {value}"],
    });
    assert.equal(t("greeting", { name: "unit" }), "Hello unit");
    assert.equal(t("plain"), "Plain text");
    assert.equal(t("englishOnly"), "Only English");
    assert.equal(t("markup", { value: "<b>safe</b>" }), "Received <b>safe</b>");
    assert.equal(t("greeting"), "Hello {name}");
    i18n.setLocale("zh-CN");
    assert.equal(t("greeting", { name: "unit" }), "你好 unit");
    assert.equal(t("plain"), "纯文本");
    assert.equal(t("englishOnly"), "Only English");
  } finally {
    i18n.cleanup();
  }
});

test("unknown keys use the caller fallback or the key itself", async () => {
  const i18n = await loadI18n({ languages: ["en-US"] });
  try {
    const t = i18n.createTranslator({ known: ["Known", "已知"] });
    assert.equal(t("missing", {}, "Fallback {value}"), "Fallback {value}");
    assert.equal(t("missing"), "missing");
    assert.equal(t("known", {}, "ignored fallback"), "Known");
    i18n.setLocale("zh-CN");
    assert.equal(t("unknown", { value: "<x>" }, "未知 {value}"), "未知 <x>");
  } finally {
    i18n.cleanup();
  }
});
