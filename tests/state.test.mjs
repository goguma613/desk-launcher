import { test } from "node:test";
import assert from "node:assert/strict";
import {
  canonical,
  isPrivateHost,
  linkName,
  linksFromText,
  mergeStates,
  normalizeState,
  parseLink,
} from "../src/stateModel.js";

/* ---- 디스크를 흉내 낸 Tauri ---- */
const disk = { data: "", failSave: false, failLoad: 0, quarantined: false };
globalThis.window = globalThis;
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    if (cmd === "load_state") {
      if (disk.failLoad-- > 0) throw "잠김";
      return disk.data;
    }
    if (cmd === "save_state") {
      if (disk.failSave) throw "디스크가 가득 찼습니다";
      disk.data = args.data;
      return null;
    }
    if (cmd === "quarantine_state") disk.quarantined = true;
    return null;
  },
};
const store = await import("../src/store.js");

const item = (id, extra = {}) => ({
  id,
  name: id,
  path: `C:\\apps\\${id}.exe`,
  kind: "app",
  ext: "exe",
  icon: { type: "auto", value: "" },
  ...extra,
});
const st = (tabs, settings = {}) =>
  normalizeState({
    tabs: Object.entries(tabs).map(([id, items]) => ({ id, name: id, items })),
    settings,
  });
const shape = (s) => Object.fromEntries(s.tabs.map((t) => [t.id, t.items.map((i) => i.id)]));

/* ---- 병합 ---- */

test("편집하는 동안 다른 창이 추가한 항목을 덮어쓰지 않는다", async () => {
  disk.data = JSON.stringify(st({ t1: [item("a")] }));
  await store.hydrate();
  const held = store.state.tabs[0].items[0];

  held.name = "입력 중";
  disk.data = JSON.stringify(st({ t1: [item("a"), item("b")] }));
  await store.flushSave();

  const saved = JSON.parse(disk.data);
  assert.deepEqual(shape(saved), { t1: ["a", "b"] });
  assert.equal(saved.tabs[0].items[0].name, "입력 중");
  assert.equal(store.state.tabs[0].items[0], held, "편집 화면이 쥔 객체가 바뀌면 안 된다");
});

test("다른 창의 저장 알림을 받아도 입력하던 값이 남는다", async () => {
  disk.data = JSON.stringify(st({ t1: [item("a")] }));
  await store.rehydrate();
  store.state.tabs[0].items[0].name = "새 이름";
  disk.data = JSON.stringify(st({ t1: [item("a")] }, { theme: "light" }));
  await store.rehydrate();
  assert.equal(store.state.tabs[0].items[0].name, "새 이름");
  assert.equal(store.state.settings.theme, "light");
  await store.flushSave();
});

test("추가 · 삭제 · 이동 · 순서 변경을 합친다", () => {
  const base = st({ t1: [item("a"), item("b"), item("c")], t2: [] });
  assert.deepEqual(
    shape(
      mergeStates(
        base,
        st({ t1: [item("c"), item("b"), item("a")], t2: [] }),
        st({ t1: [item("a"), item("b"), item("c"), item("d")], t2: [] })
      )
    ),
    { t1: ["c", "b", "a", "d"], t2: [] }
  );
  assert.deepEqual(
    shape(
      mergeStates(
        base,
        st({ t1: [item("a"), item("b")], t2: [item("c")] }),
        st({ t1: [item("b"), item("c")], t2: [] })
      )
    ),
    { t1: ["b"], t2: ["c"] }
  );
});

test("저쪽이 지운 탭에 새로 넣은 항목은 남은 탭으로 옮긴다", () => {
  const base = st({ t1: [], t2: [item("a")] });
  const out = mergeStates(base, st({ t1: [], t2: [item("a"), item("n")] }), st({ t1: [] }));
  assert.deepEqual(shape(out), { t1: ["n"] });
});

test("다른 창에서 끈 관리자 실행이 되살아나지 않는다", () => {
  const base = st({ t1: [item("a", { admin: true })] });
  const out = mergeStates(base, st({ t1: [item("a", { admin: true, name: "x" })] }), st({ t1: [item("a")] }));
  assert.equal(out.tabs[0].items[0].admin, undefined);
  assert.equal(out.tabs[0].items[0].name, "x");
});

test("한쪽만 바뀌었으면 병합 결과는 그쪽과 같다", () => {
  const base = st({ t1: [item("a"), item("b")], t2: [item("c")] });
  const next = st({ t2: [item("c"), item("a")], t1: [item("z"), item("b")] }, { opacity: 0.7 });
  assert.equal(canonical(mergeStates(base, next, base)), canonical(next));
  assert.equal(canonical(mergeStates(base, base, next)), canonical(next));
});

/* ---- 저장 ---- */

test("저장에 실패하면 알리고, 성공하면 알림을 거둔다", async () => {
  disk.failSave = true;
  store.state.settings.opacity = 0.8;
  await store.flushSave();
  assert.match(store.saveError.value, /가득/);
  disk.failSave = false;
  await store.flushSave();
  assert.equal(store.saveError.value, "");
  assert.equal(JSON.parse(disk.data).settings.opacity, 0.8);
});

test("잠깐 못 읽었다고 멀쩡한 파일을 치우지 않는다", async () => {
  disk.failLoad = 2;
  await store.hydrate();
  assert.equal(disk.quarantined, false);
  assert.equal(store.state.settings.opacity, 0.8);
});

/* ---- 검사 ---- */

test("깨진 파일도 그릴 수 있는 상태로 바꾼다", () => {
  const s = normalizeState({
    settings: { opacity: 0, theme: "zzz", preset: 3, shortcut: null, offsets: { right: { x: -32000, y: 0 } } },
    tabs: [
      null,
      {
        id: "x",
        name: 7,
        items: [null, { path: 1 }, item("a", { name: 5, icon: { type: "image", value: 9 } }), item("a")],
      },
      { id: "x", items: "?" },
    ],
    activeTabId: "없음",
  });
  assert.equal(s.settings.opacity, 0.5);
  assert.equal(s.settings.theme, "dark");
  assert.equal(s.settings.preset, "right");
  assert.equal(s.settings.shortcut, "Alt+Space");
  assert.deepEqual(s.settings.offsets.right, { x: 0, y: 0 });
  assert.deepEqual(s.tabs.map((t) => t.id), ["x", "x~2"]);
  assert.equal(s.activeTabId, "x");
  const [a, b] = s.tabs[0].items;
  assert.equal(a.name, "C:\\apps\\a.exe");
  assert.equal(a.icon.value, "");
  assert.notEqual(a.id, b.id);
  assert.equal(normalizeState(null).tabs.length, 3);
});

test("id가 없는 파일은 몇 번을 읽어도 같은 결과가 나온다", () => {
  const raw = { tabs: [{ name: "A", items: [{ path: "C:\\a.exe" }] }, { name: "B" }] };
  const once = normalizeState(raw);
  assert.equal(canonical(once), canonical(normalizeState(raw)));
  assert.equal(canonical(once), canonical(normalizeState(once)));
});

test("종류는 저장된 값이 아니라 경로로 정한다", () => {
  const kinds = [
    ["C:\\evil.exe", "url"],
    ["https://a.com", "app"],
    ["C:\\folder.exe", "folder"],
    ["C:\\한글 문서.hwp", "app"],
  ].map(([path, kind]) => st({ t: [item("a", { path, kind })] }).tabs[0].items[0].kind);
  assert.deepEqual(kinds, ["app", "url", "folder", "file"]);
});

/* ---- 링크 ---- */

test("주소 다듬기", () => {
  assert.equal(parseLink(" naver.com ").url, "https://naver.com");
  assert.equal(parseLink("HTTPS://Naver.com/A").url, "https://Naver.com/A");
  assert.equal(parseLink("localhost:3000").host, "localhost");
  for (const bad of ["", "   ", "ftp://a.com", "file:///C:/a.exe", "https://", "a b"]) {
    assert.equal(parseLink(bad), null, bad);
  }
});

test("붙여넣은 글에서 링크만 고른다", () => {
  const urls = (t) => linksFromText(t).map((l) => l.url);
  assert.deepEqual(urls(" https://a.com/x?y=1#z \r\n"), ["https://a.com/x?y=1#z"]);
  assert.deepEqual(urls("www.naver.com"), ["https://www.naver.com"]);
  assert.deepEqual(urls("https://a.com\r\n\r\nhttp://b.com"), ["https://a.com", "http://b.com"]);
  for (const no of [
    "",
    "notepad.exe",
    "회의.md",
    "C:\\a.exe",
    "javascript:alert(1)",
    "file:///C:/a.exe",
    "이거 봐 https://a.com",
    "https://a.com\n메모",
    "https://",
    Array(21).fill("https://a.com").join("\n"),
  ]) {
    assert.deepEqual(urls(no), [], no);
  }
});

test("링크 이름", () => {
  const link = parseLink("https://a.com/x");
  assert.equal(linkName("  유튜브 -\n  홈 ", link), "유튜브 - 홈");
  for (const t of ["", undefined, " \n", "https://a.com/x", "http://a.com"]) {
    assert.equal(linkName(t, link), "a.com");
  }
  assert.equal(linkName("은행\u202Emoc.live", link), "은행 moc.live");
  const long = linkName("가😀".repeat(50), link);
  assert.equal([...long].length, 60);
  assert.ok(long.endsWith("…"));
});

test("내부 주소는 구글에 묻지 않는다", () => {
  for (const h of ["localhost", "nas", "192.168.0.10", "[::1]", "erp.corp", "router.local"]) {
    assert.ok(isPrivateHost(h), h);
  }
  for (const h of ["naver.com", "github.com", "www.localhost.io"]) assert.ok(!isPrivateHost(h), h);
});
