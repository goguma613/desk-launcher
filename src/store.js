import { reactive, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";

import {
  SCHEMA_VERSION,
  MAX_TABS,
  canonical,
  extOf,
  kindOf,
  mergeStates,
  normalizeState,
} from "./stateModel.js";

export { SCHEMA_VERSION, MAX_TABS };

let counter = 0;
export function uid(prefix = "i") {
  counter += 1;
  return prefix + Date.now().toString(36) + counter.toString(36);
}

export const state = reactive(normalizeState({}));

/* ---------------------------------------------------------------------------
   항목 모델
   ---------------------------------------------------------------------------
   {
     id:   string
     name: string          표시 이름 (사용자가 수정 가능)
     path: string          실행 대상. 파일/폴더 경로 또는 http(s) URL
     kind: 'app'|'file'|'folder'|'url'
     ext:  string          소문자 확장자, 점 없음
     icon: { type: 'auto'|'builtin'|'image', value: string }
     admin?:    true    항상 관리자 권한으로 실행 (kind 'app'만)
     launches?: number  실행 횟수. 검색 결과에서 점수가 같을 때 자주 쓴 것을 앞에 둡니다
   }
   종류 · 확장자는 경로에서 다시 정합니다 (stateModel.js kindOf)
   icon.type
     auto    - 확장자로 추론, 못 찾으면 이름 첫 글자
     builtin - value = BUILTIN_ICONS 키
     image   - value = data URL (사용자가 고른 이미지)
   웹링크는 파비콘을 자동으로 시도하고 실패하면 link 아이콘으로 떨어집니다.
   --------------------------------------------------------------------------- */

export function makeItem(info) {
  const kind = kindOf(info.path, info.isDir);
  return {
    id: uid("i"),
    name: info.name || info.path,
    path: info.path,
    kind,
    ext: kind === "app" || kind === "file" ? extOf(info.path) : "",
    icon: { type: "auto", value: "" },
  };
}

/* ---------------------------------------------------------------------------
   탭 / 항목 조작
   --------------------------------------------------------------------------- */

export function activeTab() {
  return state.tabs.find((t) => t.id === state.activeTabId) || state.tabs[0];
}

export function addItems(infos, tabId = state.activeTabId) {
  const tab = state.tabs.find((t) => t.id === tabId);
  if (!tab) return 0;

  let added = 0;
  for (const info of infos) {
    // 같은 탭 안의 중복은 건너뜁니다.
    if (tab.items.some((it) => it.path === info.path)) continue;
    tab.items.push(makeItem(info));
    added += 1;
  }
  return added;
}

/** 지운 항목과 위치를 돌려줍니다. 되돌리기에 씁니다. */
export function removeItem(tabId, itemId) {
  const tab = state.tabs.find((t) => t.id === tabId);
  if (!tab) return null;
  const index = tab.items.findIndex((it) => it.id === itemId);
  if (index < 0) return null;
  const [item] = tab.items.splice(index, 1);
  return { tabId, index, item };
}

/** removeItem이 돌려준 것을 원래 자리에 다시 끼웁니다. */
export function restoreItem(undo) {
  if (!undo) return false;
  const tab = state.tabs.find((t) => t.id === undo.tabId);
  if (!tab) return false;
  if (tab.items.some((it) => it.id === undo.item.id)) return false;
  tab.items.splice(Math.min(undo.index, tab.items.length), 0, undo.item);
  return true;
}

export function moveItem(tabId, from, to) {
  const tab = state.tabs.find((t) => t.id === tabId);
  if (!tab) return;
  if (from === to || from < 0 || from >= tab.items.length) return;
  const clamped = Math.max(0, Math.min(to, tab.items.length - 1));
  const [moved] = tab.items.splice(from, 1);
  tab.items.splice(clamped, 0, moved);
}

export function addTab(name = "새 탭") {
  // UI 두 곳에서 각각 막는 것만으로는 부족합니다. 두 창에서 동시에 추가하거나
  // 설정 파일을 직접 고치면 넘어갑니다.
  if (state.tabs.length >= MAX_TABS) return null;
  const tab = { id: uid("t"), name, items: [] };
  state.tabs.push(tab);
  state.activeTabId = tab.id;
  return tab;
}

export function removeTab(tabId) {
  if (state.tabs.length <= 1) return false;
  const i = state.tabs.findIndex((t) => t.id === tabId);
  if (i < 0) return false;
  state.tabs.splice(i, 1);
  if (state.activeTabId === tabId) {
    state.activeTabId = state.tabs[Math.min(i, state.tabs.length - 1)].id;
  }
  return true;
}

export function moveTab(from, to) {
  if (to < 0 || to >= state.tabs.length || from === to) return;
  const [moved] = state.tabs.splice(from, 1);
  state.tabs.splice(to, 0, moved);
}

/* ---------------------------------------------------------------------------
   영속화
   --------------------------------------------------------------------------- */

let lastSaved = canonical(state); // 두 창이 마지막으로 맞춘 내용
let saveTimer = null;
let watching = false;

/** 설정을 읽지 못해 기본값으로 시작한 경우, 원본을 옮겨둔 경로 */
export const loadFailure = ref("");
/** 저장이 실패하고 있으면 그 이유. 다시 성공하면 "" */
export const saveError = ref("");

const SAVE_DELAY = 350;
const RETRY_DELAY = 5000;

/** 저장할 내용. 입력하는 도중의 빈 이름 같은 값은 여기서 다듬어집니다. */
function snapshot() {
  return normalizeState(JSON.parse(JSON.stringify(state)));
}

/* 저장과 읽기는 한 줄로 세웁니다. 겹치면 lastSaved가 실제 파일과 어긋납니다. */
let queue = Promise.resolve();
function enqueue(job) {
  const run = queue.then(job);
  queue = run.catch(() => {});
  return run;
}

function scheduleSave(delay = SAVE_DELAY) {
  if (saveTimer) clearTimeout(saveTimer);
  saveTimer = setTimeout(() => {
    saveTimer = null;
    enqueue(persist);
  }, delay);
}

async function persist() {
  if (canonical(snapshot()) === lastSaved) return;
  // 그 사이 다른 창이 저장한 것이 있으면 먼저 합칩니다. 안 그러면 덮어써 버립니다.
  await pull();
  const data = snapshot();
  const key = canonical(data);
  if (key === lastSaved) return;
  try {
    await invoke("save_state", { data: JSON.stringify(data) });
    lastSaved = key;
    saveError.value = "";
  } catch (e) {
    console.error("저장 실패", e);
    saveError.value = String(e);
    // 백신이 파일을 잠깐 잡고 있는 정도면 다시 하면 됩니다.
    scheduleSave(RETRY_DELAY);
  }
}

/** 창을 닫기 직전 등, 지금 당장 저장해야 할 때 */
export function flushSave() {
  if (saveTimer) {
    clearTimeout(saveTimer);
    saveTimer = null;
  }
  return enqueue(persist);
}

function rejectNewer(parsed) {
  if (typeof parsed?.version === "number" && parsed.version > SCHEMA_VERSION) {
    throw new Error(
      `더 새로운 버전의 설정입니다 (v${parsed.version}). 앱을 먼저 업데이트하세요.`
    );
  }
}

/** 파일을 읽어 다른 창이 바꾼 것을 반영합니다. 내가 아직 저장하지 않은 변경은 남습니다. */
async function pull() {
  try {
    const raw = await invoke("load_state");
    if (!raw) return;
    const parsed = JSON.parse(raw);
    rejectNewer(parsed);
    const theirs = normalizeState(parsed);
    const key = canonical(theirs);
    if (key === lastSaved) return;
    const mine = snapshot();
    apply(
      canonical(mine) === lastSaved
        ? theirs
        : mergeStates(JSON.parse(lastSaved), mine, theirs)
    );
    lastSaved = key;
  } catch (e) {
    console.error("설정을 다시 읽지 못했습니다", e);
  }
}

/**
 * 내용을 **id 기준으로 기존 객체에 병합**합니다.
 *
 * 통째로 갈아끼우면 안 됩니다. 편집 화면이 붙들고 있는 항목 객체나 입력칸의
 * v-model 바인딩이 끊겨서, 화면에는 입력되는 것처럼 보이는데 실제로는 버려진
 * 객체에 쓰이게 됩니다.
 */
function apply(next) {
  Object.assign(state.settings, next.settings);

  const tabById = new Map(state.tabs.map((t) => [t.id, t]));
  const itemById = new Map(
    state.tabs.flatMap((t) => t.items).map((it) => [it.id, it])
  );

  state.tabs = next.tabs.map((inc) => {
    const items = inc.items.map((incItem) => {
      const item = itemById.get(incItem.id);
      if (!item) return incItem;
      // 선택 필드(admin 등)는 없으면 지웁니다. 남겨 두면 다른 창에서 끈 것이 되살아납니다.
      for (const key of Object.keys(item)) if (!(key in incItem)) delete item[key];
      for (const [key, value] of Object.entries(incItem)) {
        if (canonical(item[key]) !== canonical(value)) item[key] = value;
      }
      return item;
    });
    const tab = tabById.get(inc.id);
    if (!tab) return { ...inc, items };
    tab.name = inc.name;
    tab.items = items;
    return tab;
  });
  state.activeTabId = next.activeTabId;
}

/** 백신 등이 파일을 잠깐 잡고 있을 수 있습니다. 한 번 실패했다고 멀쩡한 파일을
    손상된 것으로 치우지 않도록 몇 번 다시 읽습니다. */
async function readState(attempts = 3) {
  for (let i = 1; ; i++) {
    try {
      return await invoke("load_state");
    } catch (e) {
      if (i >= attempts) throw e;
      await new Promise((r) => setTimeout(r, 300));
    }
  }
}

export async function hydrate() {
  try {
    const raw = await readState();
    if (raw) {
      const parsed = JSON.parse(raw);
      // 미래 버전 파일을 낮은 버전으로 해석해 덮어쓰지 않습니다.
      rejectNewer(parsed);
      apply(normalizeState(parsed));
    }
  } catch (e) {
    console.error("설정을 불러오지 못했습니다. 기본값으로 시작합니다.", e);
    // 원본을 덮어쓰기 전에 옆으로 치워 둡니다. 안 그러면 창을 한 번 움직이는
    // 것만으로 손상된 원본이 기본값으로 덮어써져 영구 유실됩니다.
    try {
      const moved = await invoke("quarantine_state");
      if (moved) loadFailure.value = moved;
    } catch (err) {
      console.error("원본을 보존하지 못했습니다", err);
    }
  }

  lastSaved = canonical(snapshot());
  if (!watching) {
    watching = true;
    watch(state, () => scheduleSave(), { deep: true });
  }
}

/** 백업 · 가져온 파일의 내용으로 지금 상태를 통째로 바꾸고 바로 저장합니다.
    다른 창은 저장 알림을 받아 따라옵니다. 덮어쓰기 전 백업은 부르는 쪽에서 남깁니다. */
export async function replaceState(raw) {
  const parsed = JSON.parse(raw);
  rejectNewer(parsed);
  if (!Array.isArray(parsed?.tabs) || parsed.tabs.length === 0) {
    throw new Error("탭이 없는 설정 파일입니다");
  }
  apply(normalizeState(parsed));
  await flushSave();
  if (saveError.value) throw new Error(saveError.value);
}

/** 다른 창이 저장했다는 알림을 받았을 때 */
export function rehydrate() {
  return enqueue(pull);
}
