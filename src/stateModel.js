/**
 * 상태의 모양 · 검사 · 병합. Vue와 Tauri를 모르는 순수 함수만 둡니다.
 * (tests/state.test.mjs가 그대로 불러다 검사합니다)
 */

export const SCHEMA_VERSION = 1;

/** 탭 최대 개수. 시안이 3~8개를 전제로 설계됐습니다. */
export const MAX_TABS = 8;

const APP_EXT = ["exe", "lnk", "bat", "cmd", "msi", "com"];

export function defaultSettings() {
  return {
    preset: "right", // right | bottom | center
    mode: "desktop", // desktop(맨 아래) | overlay(항상 위)
    theme: "dark", // dark | light
    shortcut: "Alt+Space",
    autostart: false,
    showNames: true,
    // 시안 기준 다크 .96 / 라이트 .97. 설정에서 조절합니다.
    opacity: 0.96,
    // 띄울 모니터의 장치 이름. 빈 값이면 주 모니터.
    monitor: "",
    // 하단 바 폭. false = 화면 전체(시안), true = 항목에 맞춰 가운데(독)
    barFit: false,
    // 프리셋 기본 위치에서 사용자가 끌어 옮긴 만큼의 보정값
    offsets: {
      right: { x: 0, y: 0 },
      bottom: { x: 0, y: 0 },
      center: { x: 0, y: 0 },
    },
  };
}

/* ---------------------------------------------------------------------------
   웹 링크
   --------------------------------------------------------------------------- */

export function isWebUrl(path) {
  return /^https?:\/\//i.test(path);
}

/** 입력한 주소를 등록할 수 있는 형태로. 못 쓰는 주소면 null */
export function parseLink(input) {
  let url = String(input || "").trim();
  if (!url) return null;
  if (!isWebUrl(url)) {
    if (/^[a-z][a-z0-9+.-]*:\/\//i.test(url)) return null; // ftp:// · file:// 등
    url = "https://" + url;
  }
  url = url.replace(/^https?/i, (s) => s.toLowerCase());
  try {
    const host = new URL(url).hostname;
    return host ? { url, host } : null;
  } catch {
    return null;
  }
}

/** 한 번에 붙여 넣을 수 있는 링크 수. 넘치면 잘못 복사한 것으로 봅니다. */
const MAX_PASTE = 20;

/**
 * 복사한 글에서 링크만. 줄마다 주소 하나씩이어야 하고, 다른 글이 섞여 있으면 []
 * 직접 입력할 때와 달리 http(s):// 나 www. 로 시작해야 합니다. 안 그러면 복사해 둔
 * 「notepad.exe」나 「회의.md」도 주소로 등록됩니다.
 */
export function linksFromText(input) {
  const lines = String(input || "")
    .split(/[\r\n]+/)
    .map((l) => l.trim())
    .filter(Boolean);
  if (!lines.length || lines.length > MAX_PASTE) return [];
  const links = lines.map((l) =>
    /\s/.test(l) || !(isWebUrl(l) || /^www\./i.test(l)) ? null : parseLink(l)
  );
  return links.every(Boolean) ? links : [];
}

/** 링크 항목의 이름. 페이지 제목이 없거나 주소 그대로면 사이트 이름을 씁니다. */
export function linkName(title, link) {
  const name = String(title || "")
    // 줄바꿈 · 제어 문자 · 글자 방향을 뒤집는 문자는 이름을 속이는 데 쓰입니다.
    .replace(/[\p{Cc}\u200e\u200f\u202a-\u202e\u2066-\u2069]+/gu, " ")
    .replace(/\s+/g, " ")
    .trim();
  if (!name || name === link.url || isWebUrl(name)) return link.host;
  const chars = [...name];
  return chars.length > 60 ? chars.slice(0, 59).join("") + "…" : name;
}

/**
 * 집 · 회사 안에서만 쓰는 주소인지. 이런 이름은 구글 파비콘 서비스가 알 수도
 * 없고, 내부 서버 이름을 밖으로 알려 줄 이유도 없습니다.
 */
export function isPrivateHost(host) {
  const h = String(host || "").toLowerCase();
  if (!h.includes(".") || h.startsWith("[")) return true; // localhost · nas · IPv6
  if (/^\d+\.\d+\.\d+\.\d+$/.test(h)) return true;
  return /\.(local|lan|internal|intranet|corp|home|localhost|test|home\.arpa)$/.test(h);
}

/* ---------------------------------------------------------------------------
   검사
   ---------------------------------------------------------------------------
   설정 파일은 사람이 고칠 수도, 남에게 받은 것일 수도 있습니다. 화면이 기대하는
   모양이 아닌 값은 여기서 전부 걸러 냅니다. 이름이 숫자이기만 해도 검색이
   멈추고, 불투명도가 0이면 런처가 보이지 않습니다.
   --------------------------------------------------------------------------- */

const text = (v) => (typeof v === "string" ? v : "");
const oneOf = (v, list, fallback) => (list.includes(v) ? v : fallback);
const bool = (v, fallback) => (typeof v === "boolean" ? v : fallback);

/** 어떤 모니터에서도 나올 수 없는 보정값인지.
    최소화된 창의 좌표(-32000)가 보정값으로 저장된 적이 있습니다. */
export function isSaneOffset(o) {
  return (
    !!o &&
    Number.isFinite(o.x) &&
    Number.isFinite(o.y) &&
    Math.abs(o.x) <= 8000 &&
    Math.abs(o.y) <= 8000
  );
}

function normalizeSettings(saved) {
  const base = defaultSettings();
  if (!saved || typeof saved !== "object") return base;
  const offset = (o) => (isSaneOffset(o) ? { x: o.x, y: o.y } : { x: 0, y: 0 });
  return {
    // 모르는 값은 남겨 둡니다. 새 버전에서 쓰던 파일일 수 있습니다.
    ...saved,
    preset: oneOf(saved.preset, ["right", "bottom", "center"], base.preset),
    mode: oneOf(saved.mode, ["desktop", "overlay"], base.mode),
    theme: oneOf(saved.theme, ["dark", "light"], base.theme),
    shortcut: typeof saved.shortcut === "string" ? saved.shortcut : base.shortcut,
    autostart: bool(saved.autostart, base.autostart),
    showNames: bool(saved.showNames, base.showNames),
    opacity: Number.isFinite(saved.opacity)
      ? Math.min(1, Math.max(0.5, saved.opacity))
      : base.opacity,
    monitor: text(saved.monitor),
    barFit: bool(saved.barFit, base.barFit),
    offsets: {
      right: offset(saved.offsets?.right),
      bottom: offset(saved.offsets?.bottom),
      center: offset(saved.offsets?.center),
    },
  };
}

export function extOf(path) {
  const m = /[^\\/.][^\\/]*\.([^.\\/]+)$/.exec(path);
  return m ? m[1].toLowerCase() : "";
}

/** 종류는 저장된 값을 믿지 않고 경로에서 정합니다. 프로그램을 웹 링크로
    표시해 둔 파일이 있으면 무엇이 실행될지 알 수 없습니다. */
export function kindOf(path, isDir) {
  if (isWebUrl(path)) return "url";
  if (isDir) return "folder";
  return APP_EXT.includes(extOf(path)) ? "app" : "file";
}

function normalizeItem(it, id) {
  const kind = kindOf(it.path, it.kind === "folder");
  const type = oneOf(it.icon?.type, ["auto", "builtin", "image"], "auto");
  const out = {
    id,
    name: text(it.name).trim() ? it.name : it.path,
    path: it.path,
    kind,
    ext: kind === "app" || kind === "file" ? extOf(it.path) : "",
    icon: { type, value: text(it.icon?.value) },
  };
  if (it.admin === true) out.admin = true;
  if (Number.isFinite(it.launches) && it.launches >= 1) {
    out.launches = Math.min(Math.floor(it.launches), 9999);
  }
  return out;
}

/** 없거나 겹치는 id를 채웁니다. 같은 파일을 다시 읽어도 같은 id가 나와야
    두 창이 서로 다른 항목으로 오해하지 않으므로 무작위로 만들지 않습니다. */
function idMaker() {
  const used = new Set();
  return (wanted, fallback) => {
    const base = text(wanted) || fallback;
    let id = base;
    for (let n = 2; used.has(id); n++) id = `${base}~${n}`;
    used.add(id);
    return id;
  };
}

function normalizeTabs(saved) {
  const tabId = idMaker();
  const itemId = idMaker();
  const list = Array.isArray(saved)
    ? saved.filter((t) => t && typeof t === "object").slice(0, MAX_TABS)
    : [];
  const source = list.length
    ? list
    : [{ name: "게임" }, { name: "유틸" }, { name: "브라우저" }];
  return source.map((tab, ti) => ({
    id: tabId(tab.id, `t-${ti}`),
    name: text(tab.name).trim() ? tab.name : "탭",
    items: (Array.isArray(tab.items) ? tab.items : [])
      .filter((it) => it && typeof it.path === "string" && it.path)
      .map((it, ii) => normalizeItem(it, itemId(it.id, `i-${ti}-${ii}`))),
  }));
}

/** 어떤 값이 들어와도 화면이 그릴 수 있는 온전한 상태를 돌려줍니다. */
export function normalizeState(raw) {
  const saved = raw && typeof raw === "object" ? raw : {};
  const tabs = normalizeTabs(saved.tabs);
  return {
    version: SCHEMA_VERSION,
    settings: normalizeSettings(saved.settings),
    tabs,
    activeTabId: tabs.some((t) => t.id === saved.activeTabId)
      ? saved.activeTabId
      : tabs[0].id,
  };
}

/* ---------------------------------------------------------------------------
   병합
   ---------------------------------------------------------------------------
   런처와 설정 창은 같은 파일을 통째로 저장합니다. 한쪽이 옛 내용을 들고 있다가
   저장하면 그 사이 다른 쪽이 추가한 항목이 사라집니다. 그래서 마지막으로 맞춰 둔
   내용(base)을 기준으로 내가 바꾼 것(mine)과 저쪽이 바꾼 것(theirs)을 합칩니다.
   같은 값을 둘 다 바꿨으면 내 것을 씁니다. 지금 입력 중인 쪽이기 때문입니다.
   --------------------------------------------------------------------------- */

/** 키 순서와 무관한 비교용 문자열 */
export function canonical(value) {
  return JSON.stringify(value, (_, v) =>
    v && typeof v === "object" && !Array.isArray(v)
      ? Object.fromEntries(Object.keys(v).sort().map((k) => [k, v[k]]))
      : v
  );
}

const same = (a, b) => canonical(a) === canonical(b);

function mergeFields(base, mine, theirs, skip = []) {
  const out = {};
  for (const key of new Set([...Object.keys(theirs), ...Object.keys(mine)])) {
    if (skip.includes(key)) continue;
    const from = same(mine[key], base?.[key]) ? theirs : mine;
    if (from[key] !== undefined) out[key] = from[key];
  }
  return out;
}

/** 내가 순서를 바꿨으면 내 순서, 아니면 저쪽 순서. 한쪽에만 있는 것은 뒤에 붙입니다. */
function mergeOrder(base, mine, theirs) {
  if (same(base, theirs)) return [...new Set([...mine, ...theirs])];
  const inMine = new Set(mine);
  const inBase = new Set(base);
  const moved = !same(
    base.filter((id) => inMine.has(id)),
    mine.filter((id) => inBase.has(id))
  );
  return [...new Set(moved ? [...mine, ...theirs] : [...theirs, ...mine])];
}

function indexItems(state) {
  const out = new Map();
  for (const tab of state.tabs) {
    for (const item of tab.items) out.set(item.id, { tabId: tab.id, item });
  }
  return out;
}

/** 저쪽이나 내가 지운 것(base에는 있는데 한쪽에 없음)은 지운 채로 둡니다. */
const survives = (id, base, mine, theirs) =>
  base.has(id) ? mine.has(id) && theirs.has(id) : true;

export function mergeStates(base, mine, theirs) {
  const settings = mergeFields(base.settings, mine.settings, theirs.settings, ["offsets"]);
  settings.offsets = mergeFields(
    base.settings.offsets,
    mine.settings.offsets,
    theirs.settings.offsets
  );

  const byId = (s) => new Map(s.tabs.map((t) => [t.id, t]));
  const [bt, mt, tt] = [byId(base), byId(mine), byId(theirs)];
  let tabIds = mergeOrder([...bt.keys()], [...mt.keys()], [...tt.keys()])
    .filter((id) => survives(id, bt, mt, tt))
    .slice(0, MAX_TABS);
  if (!tabIds.length) tabIds = [...tt.keys()];

  const [bi, mi, ti] = [indexItems(base), indexItems(mine), indexItems(theirs)];
  const placed = new Map(); // 항목 id → { tabId, item }
  for (const id of new Set([...ti.keys(), ...mi.keys()])) {
    if (!survives(id, bi, mi, ti)) continue;
    const [b, m, t] = [bi.get(id), mi.get(id), ti.get(id)];
    let tabId = !t || (m && m.tabId !== b?.tabId) ? m.tabId : t.tabId;
    if (!tabIds.includes(tabId)) {
      // 탭과 함께 지워진 항목은 그대로 지우고, 그 사이 새로 넣은 것만 살립니다.
      if (b?.tabId === tabId) continue;
      tabId = tabIds[0];
    }
    const item = m && t ? mergeFields(b?.item, m.item, t.item) : (m || t).item;
    placed.set(id, { tabId, item });
  }

  const idsIn = (map, id) => (map.get(id)?.items || []).map((it) => it.id);
  const tabs = tabIds.map((id) => {
    const order = mergeOrder(idsIn(bt, id), idsIn(mt, id), idsIn(tt, id));
    const here = [...placed.keys()].filter((k) => placed.get(k).tabId === id);
    const sorted = [...order.filter((k) => here.includes(k)), ...here.filter((k) => !order.includes(k))];
    const [m, t] = [mt.get(id), tt.get(id)];
    const head = m && t ? mergeFields(bt.get(id), m, t, ["items"]) : m || t;
    return { ...head, items: sorted.map((k) => placed.get(k).item) };
  });

  const activeTabId = same(mine.activeTabId, base.activeTabId)
    ? theirs.activeTabId
    : mine.activeTabId;
  return normalizeState({ settings, tabs, activeTabId });
}
