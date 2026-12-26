import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { errorMessage } from "./feedback";
import { isUpdateStatus, needsAttention } from "./update";
import { EMPTY_SNAPSHOT, isSplit, isTabsSnapshot, type Pane, type TabsSnapshot } from "./tabs";
import "./App.css";
import { DownloadNotice } from "./DownloadNotice";

const DEFAULT_URL = "https://www.feishu.cn/drive/home/";

interface DropTarget { pane: Pane; before: string | null; split: boolean; }
interface BarError { message: string; retry?: () => void; }

const TAB_GAP = 3;
const ARROW_WIDTH = 24;
const MIN_TAB_WIDTH = 110;

function TabScroller({ name, count, selected, index, children }: {
  name: string; count: number; selected: string | null; index: number; children: React.ReactNode;
}) {
  const rail = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(0);
  const [edges, setEdges] = useState({ left: false, right: false });

  // Measure the available space including the arrows, so showing them never
  // changes the overflow decision. Leave room for whole tabs at either end.
  useLayoutEffect(() => {
    const element = rail.current!;
    const measure = () => setWidth(element.clientWidth);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  const overflow = count > 1 && width > 0 && count * (MIN_TAB_WIDTH + TAB_GAP) - TAB_GAP > width;
  const slots = overflow
    ? Math.max(1, Math.floor((width - 2 * ARROW_WIDTH + TAB_GAP) / (MIN_TAB_WIDTH + TAB_GAP)))
    : Math.max(1, count);

  const updateEdges = () => {
    const el = list.current!;
    const left = el.scrollLeft > 1;
    const right = el.scrollLeft + el.clientWidth < el.scrollWidth - 1;
    setEdges(old => old.left === left && old.right === right ? old : { left, right });
  };
  useLayoutEffect(() => {
    const el = list.current!;
    el.children[index]?.scrollIntoView({ block: "nearest", inline: "nearest" });
    updateEdges();
  }, [selected, index, width, count]);

  const reveal = (direction: "left" | "right") => {
    const el = list.current!;
    const bounds = el.getBoundingClientRect();
    const tabs = Array.from(el.children);
    const next = direction === "left"
      ? tabs.reverse().find(tab => tab.getBoundingClientRect().left < bounds.left - 1)
      : tabs.find(tab => tab.getBoundingClientRect().right > bounds.right + 1);
    next?.scrollIntoView({ block: "nearest", inline: direction === "left" ? "start" : "end" });
  };
  const arrow = (direction: "left" | "right") => {
    const title = direction === "left" ? "向左滚动标签" : "向右滚动标签";
    return <button type="button" className="tab-arrow" style={{ width: ARROW_WIDTH }}
      disabled={!edges[direction]} title={title} aria-label={name + "，" + title} onClick={() => reveal(direction)}>
      <svg aria-hidden="true" width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
        <path d={direction === "left" ? "M10 3.5 5.5 8 10 12.5" : "M6 3.5 10.5 8 6 12.5"} />
      </svg>
    </button>;
  };

  return <div ref={rail} className="tab-rail" style={{ width: Math.max(0, count * (178 + TAB_GAP) - TAB_GAP) }}>
    {overflow && arrow("left")}
    <div ref={list} className="tab-scroll" role="tablist" aria-label={name} aria-describedby="tab-help" data-tauri-drag-region
      style={{ gap: TAB_GAP, gridAutoColumns: `calc((100% - ${(slots - 1) * TAB_GAP}px) / ${slots})` }}
      onScroll={updateEdges}
      onWheel={event => {
        if (!event.ctrlKey && Math.abs(event.deltaY) > Math.abs(event.deltaX)) {
          const unit = event.deltaMode === 1 ? 24 : event.deltaMode === 2 ? event.currentTarget.clientWidth : 1;
          event.currentTarget.scrollLeft += event.deltaY * unit;
        }
      }}>
      {children}
    </div>
    {overflow && arrow("right")}
  </div>;
}

export default function App() {
  const [snapshot, setSnapshot] = useState<TabsSnapshot>(EMPTY_SNAPSHOT);
  const { active, layout, viewport, leftTabs, rightTabs } = snapshot;
  const pages = new Map(snapshot.tabs.map(tab => [tab.label, tab]));
  const left = layout.mode === "single" ? layout.tab : isSplit(layout) ? layout.left : null;
  const right = layout.mode === "split" ? layout.right : null;
  const stripIds = (pane: Pane) => pane === "left" ? leftTabs : rightTabs;
  const latestRevision = useRef(-1);
  const [maximized, setMaximized] = useState(false);
  const [updateReady, setUpdateReady] = useState(false);
  const [error, setError] = useState<BarError | null>(null);
  const [notice, setNotice] = useState<{ message: string } | null>(null);
  const dismissNotice = useCallback(() => setNotice(null), []);
  const [connectionAttempt, setConnectionAttempt] = useState(0);
  const tabButtons = useRef(new Map<string, HTMLButtonElement>());
  const drag = useRef<{ label: string; x: number; y: number; session: number; moved: boolean } | null>(null);
  const [drop, setDrop] = useState<DropTarget | null>(null);
  const suppressClick = useRef(false);
  const focusAfterClose = useRef<string | null>(null);
  const newTabButton = useRef<HTMLButtonElement>(null);
  const splitLock = useRef(false);
  const [splitBusy, setSplitBusy] = useState(false);
  const split = isSplit(layout);
  const splitAction = layout.mode === "picking" ? "取消选页" : split ? "合并两栏" : "分屏浏览";


  const reportError = useCallback((context: string, reason: unknown, retry?: () => void) => {
    setError({ message: `${context}：${errorMessage(reason)}`, retry });
  }, []);

  const perform = useCallback(async function run(context: string, operation: () => Promise<unknown>): Promise<boolean> {
    setError(null);
    try { await operation(); return true; }
    catch (reason) {
      reportError(context, reason, () => { void run(context, operation); });
      return false;
    }
  }, [reportError]);

  useEffect(() => {
    const win = getCurrentWindow();
    let disposed = false;
    let unresize: (() => void) | undefined;
    const refresh = () => {
      void win.isMaximized().then((value) => {
        if (!disposed) setMaximized(value);
      }).catch((reason) => {
        if (!disposed) reportError("无法读取窗口状态", reason);
      });
    };
    refresh();
    void win.onResized(refresh).then((unlisten) => {
      if (disposed) unlisten(); else unresize = unlisten;
    }).catch((reason) => {
      if (!disposed) reportError("无法监听窗口变化", reason);
    });
    return () => { disposed = true; unresize?.(); };
  }, [reportError]);

  useEffect(() => {
    let disposed = false;
    const unlisteners: Array<() => void> = [];
    const track = (unlisten: () => void) => {
      if (disposed) unlisten(); else unlisteners.push(unlisten);
    };
    const receiveTabs = (next: unknown) => {
      if (disposed || !isTabsSnapshot(next) || next.revision < latestRevision.current) return;
      latestRevision.current = next.revision;
      setSnapshot(next);
    };
    const retry = () => { setError(null); setConnectionAttempt((attempt) => attempt + 1); };

    // Subscribe before requesting the snapshot. Revision rejects a stale reply.
    void (async () => {
      try {
        track(await listen<unknown>("tabs-changed", (event) => receiveTabs(event.payload)));
        if (!disposed) {
          const next = await invoke<unknown>("list_tabs");
          if (!isTabsSnapshot(next)) throw new Error("标签页状态格式无效，请重试");
          receiveTabs(next);
        }
      } catch (reason) {
        if (!disposed) reportError("无法读取标签页", reason, retry);
      }
    })();
    void (async () => {
      let eventsReceived = 0;
      try {
        track(await listen<unknown>("update-status", (event) => {
          if (!isUpdateStatus(event.payload)) return;
          eventsReceived += 1;
          if (!disposed) setUpdateReady(needsAttention(event.payload));
        }));
        if (disposed) return;
        const seen = eventsReceived;
        const status = await invoke<unknown>("get_update_status");
        if (!isUpdateStatus(status)) throw new Error("更新状态格式无效，请重试");
        if (!disposed && seen === eventsReceived) setUpdateReady(needsAttention(status));
      } catch (reason) {
        if (!disposed) reportError("无法读取更新状态", reason, retry);
      }
    })();
    void listen<unknown>("ui-error", (event) => {
      const payload = event.payload as { message?: unknown } | null;
      if (!disposed && payload && typeof payload.message === "string" && payload.message.length <= 16384) setError({ message: payload.message });
    }).then(track).catch((reason) => {
      if (!disposed) reportError("无法监听操作提示", reason, retry);
    });
    void listen<unknown>("ui-notice", (event) => {
      const payload = event.payload as { message?: unknown } | null;
      if (!disposed && payload && typeof payload.message === "string" && payload.message.length <= 16384) {
        setNotice({ message: payload.message });
      }
    }).then(track).catch((reason) => {
      if (!disposed) reportError("无法监听下载提示", reason, retry);
    });
    return () => { disposed = true; unlisteners.forEach((unlisten) => unlisten()); };
  }, [connectionAttempt, reportError]);

  useEffect(() => {
    const closed = focusAfterClose.current;
    if (closed && !leftTabs.includes(closed) && !rightTabs.includes(closed)) {
      focusAfterClose.current = null;
      (active && tabButtons.current.get(active) || newTabButton.current)?.focus();
    }
  }, [active, leftTabs, rightTabs]);

  const newTab = (pane: Pane) => {
    void perform("无法新建标签页", () => invoke("create_tab", { url: DEFAULT_URL, pane }));
  };
  const activateTab = (label: string, keyboard = false) => {
    if (keyboard) tabButtons.current.get(label)?.focus();
    void perform("无法切换标签页", () => invoke("activate_tab", { label, focusContent: !keyboard }));
  };
  const closeTab = (label: string, keyboard = false) => {
    focusAfterClose.current = keyboard ? label : null;
    void perform("无法关闭标签页", () => invoke("close_tab", { label, focusContent: !keyboard })).then((ok) => {
      if (!ok) focusAfterClose.current = null;
    });
  };
  const moveTab = (label: string, target: DropTarget, session: number) => {
    void perform("无法移动标签", () => invoke("move_tab", { label, ...target, session }));
  };
  const divider = viewport.suspended ? Math.round(viewport.width * 0.42) : (viewport.leftWidth + viewport.rightX) / 2;
  // The toolbar is a separate WebView. Pointer capture keeps coordinates relative
  // to its top-left corner even when the pointer is over a document.
  const dropTarget = (x: number, y: number, label: string): DropTarget | null => {
    if (x < 0 || x > window.innerWidth || y < 0 || y > viewport.height + window.innerHeight) return null;
    const edge = Math.min(160, window.innerWidth * 0.16);
    if (!split && y >= window.innerHeight) {
      if (!viewport.canSplit || leftTabs.length < 2 || (x > edge && x < window.innerWidth - edge)) return null;
      return { pane: x < edge ? "left" : "right", before: null, split: true };
    }
    const pane = split && x >= divider ? "right" : "left";
    if (y >= window.innerHeight && stripIds(pane).includes(label)) return null;
    const before = stripIds(pane).find(id => {
      if (id === label || y >= window.innerHeight) return false;
      const rect = tabButtons.current.get(id)?.closest(".tab")?.getBoundingClientRect();
      return rect && x < rect.left + rect.width / 2;
    }) ?? null;
    return { pane, before, split: false };
  };
  const cancelDrag = () => { drag.current = null; setDrop(null); };
  const navigateTabs = (event: React.KeyboardEvent, pane: Pane, label: string, index: number) => {
    const ids = stripIds(pane);
    if (event.key === "Escape") {
      cancelDrag();
      return;
    }
    if (event.ctrlKey && event.shiftKey && ["ArrowLeft", "ArrowRight"].includes(event.key)) {
      event.preventDefault();
      const to = event.key === "ArrowLeft" ? "left" : "right";
      if (!split || to !== pane) moveTab(label, { pane: to, before: null, split: !split }, snapshot.pickerSession);
      return;
    }
    let next: number;
    switch (event.key) {
      case "ArrowLeft": next = index - 1; break;
      case "ArrowRight": next = index + 1; break;
      case "Home": next = 0; break;
      case "End": next = ids.length - 1; break;
      case "Delete": event.preventDefault(); closeTab(label, true); return;
      default: return;
    }
    event.preventDefault();
    activateTab(ids[(next + ids.length) % ids.length], true);
  };

  const toolbarShortcut = (event: React.KeyboardEvent) => {
    if (event.defaultPrevented || event.altKey || !event.ctrlKey) return;
    const target = event.target as HTMLElement;
    const strip = target.closest<HTMLElement>("[data-pane]");
    const focused = isSplit(layout) ? layout.focused : "left";
    const pane = strip ? (strip.dataset.pane === "right" ? "right" : "left") : focused;
    const ids = stripIds(pane);
    const label = target.closest<HTMLElement>("[data-label]")?.dataset.label ?? (pane === "left" ? left : right);
    if (event.key.toLowerCase() === "t") {
      event.preventDefault();
      newTab(pane);
    } else if (label && event.key.toLowerCase() === "w") {
      event.preventDefault();
      closeTab(label, true);
    } else if (label && event.key === "Tab") {
      event.preventDefault();
      activateTab(ids[(ids.indexOf(label) + (event.shiftKey ? -1 : 1) + ids.length) % ids.length], true);
    }
  };

  const renderStrip = (pane: Pane, selected: string | null) => {
    const ids = stripIds(pane);
    const side = pane === "left" ? "左栏" : "右栏";
    const receiving = drop?.pane === pane && !drop.split;
    return <div className={`strip ${receiving ? "receiving" : ""}`} data-pane={pane} data-tauri-drag-region
      style={split && pane === "left" ? { flex: `0 0 ${divider}px` } : undefined}>
      <TabScroller name={split ? side + "标签" : "打开的文档"} count={ids.length} selected={selected} index={selected ? ids.indexOf(selected) : -1}>
        {ids.map((label, index) => {
          const tab = pages.get(label)!;
          const current = label === selected;
          return <div key={label} data-label={label} role="presentation"
            className={`tab ${current ? "active" : ""} ${active === label ? "focused" : ""} ${receiving && drop.before === label ? "insert" : ""} ${receiving && !drop.before && index === ids.length - 1 ? "insert-end" : ""}`}
            onMouseDown={event => { if (event.button === 1) { event.preventDefault(); closeTab(label); } }}>
            <button type="button" role="tab" className="tab-select" aria-selected={current}
              tabIndex={current && !error ? 0 : -1} title={tab.title} aria-label={tab.title}
              ref={element => { if (element) tabButtons.current.set(label, element); else tabButtons.current.delete(label); }}
              onKeyDown={event => navigateTabs(event, pane, label, index)}
              onPointerDown={event => {
                if (event.button !== 0 || !event.isPrimary) return;
                suppressClick.current = false;
                event.currentTarget.setPointerCapture(event.pointerId);
                drag.current = { label, x: event.clientX, y: event.clientY, moved: false, session: snapshot.pickerSession };
              }}
              onPointerMove={event => {
                const start = drag.current;
                if (!start || start.label !== label) return;
                if (!start.moved && Math.hypot(event.clientX - start.x, event.clientY - start.y) < 5) return;
                start.moved = true;
                suppressClick.current = true;
                setDrop(dropTarget(event.clientX, event.clientY, label));
              }}
              onPointerUp={event => {
                const start = drag.current;
                cancelDrag();
                if (!start?.moved) return;
                const target = dropTarget(event.clientX, event.clientY, label);
                if (target) moveTab(label, target, start.session);
              }}
              onLostPointerCapture={cancelDrag}
              onClick={event => { if (!event.detail || !suppressClick.current) activateTab(label); }}>
              <span className="tab-title">{tab.title}</span>
              {tab.loading && <span className="tab-loading" aria-label="加载中"/>}
            </button>
            {tab.error && <button type="button" className="tab-close tab-load-error" title={`${tab.error}；点击重试`} aria-label="重试加载页面" onClick={() => { void perform("无法重试", () => invoke("reload_tab", { label })); }}>↻</button>}
            <button type="button" className="tab-close" aria-label={`关闭 ${tab.title}`} title={`关闭 ${tab.title}`}
              tabIndex={current && !error ? 0 : -1} onClick={event => closeTab(label, event.detail === 0)}>
              <svg aria-hidden="true" width="12" height="12" viewBox="0 0 12 12"><path d="M2 2 L10 10 M10 2 L2 10" stroke="currentColor" strokeWidth="1.3" /></svg>
            </button>
          </div>;
        })}
      </TabScroller>
      <button type="button" className="newtab" ref={pane === "left" ? newTabButton : undefined} onClick={() => newTab(pane)}
        title={split ? side + "新建标签页" : "新建标签页"} aria-label={split ? side + "新建标签页" : "新建标签页"}>
        <svg aria-hidden="true" width="14" height="14" viewBox="0 0 12 12"><path d="M6 1.5 V10.5 M1.5 6 H10.5" stroke="currentColor" strokeWidth="1.3" /></svg>
      </button>
    </div>;
  };

  return (
    <div className="app">
      <div className="tabbar" onKeyDown={toolbarShortcut} data-tauri-drag-region>
        <div className="tab-workspace" data-tauri-drag-region>
          {renderStrip("left", left)}
          {split && renderStrip("right", right)}
          {drop?.split && <span className={`split-hint ${drop.pane}`}>{drop.pane === "left" ? "在左侧分栏" : "在右侧分栏"}</span>}
          {error && <div className="bar-error">
            <span className="bar-error-text" role="alert" tabIndex={0} title={error.message}>{error.message}</span>
            {error.retry && <button type="button" onClick={error.retry}>重试</button>}
            <button type="button" aria-label="关闭提示" title="关闭提示" onClick={() => {
              setError(null);
              requestAnimationFrame(() => { (active ? tabButtons.current.get(active) : newTabButton.current)?.focus(); });
            }}>×</button>
          </div>}
        </div>
        {notice && <DownloadNotice notice={notice} onDismiss={dismissNotice} onClose={() => {
          dismissNotice();
          (active ? tabButtons.current.get(active) : newTabButton.current)?.focus();
        }} />}
        <div className={`split-controls ${split ? "on" : ""}`}>
          <button type="button" className="split-toggle" aria-pressed={split} disabled={splitBusy || !leftTabs.length || (!split && !viewport.canSplit)}
            title={!split && !viewport.canSplit ? "请先扩大窗口再分屏" : splitAction}
            aria-label={splitAction}
            onClick={() => {
              if (splitLock.current) return;
              splitLock.current = true; setSplitBusy(true);
              void perform("无法切换分屏", () => invoke("set_split", { enabled: !split }))
                .finally(() => { splitLock.current = false; setSplitBusy(false); });
            }}>
            <svg aria-hidden="true" width="16" height="16" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.5"><rect x="2" y="3" width="16" height="14" rx="2"/><path d="M10 3v14"/></svg>
            <span>{layout.mode === "picking" ? "取消" : split ? "合并" : "分屏"}</span>
          </button>

        </div>
        <button type="button" className={`settings-btn ${updateReady ? "dot" : ""}`}
          onClick={() => { void perform("无法打开设置", () => invoke("open_settings", { tab: updateReady ? "about" : "font" })); }}
          title={updateReady ? "设置：有更新待处理" : "设置"} aria-label={updateReady ? "设置：有更新待处理" : "设置"}>
          <svg aria-hidden="true" width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
            <circle cx="12" cy="12" r="3" />
            <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1 0 2.83 2 2 0 0 1-2.83 0l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-2 2 2 2 0 0 1-2-2v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83 0 2 2 0 0 1 0-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1-2-2 2 2 0 0 1 2-2h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 0-2.83 2 2 0 0 1 2.83 0l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 2-2 2 2 0 0 1 2 2v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 0 2 2 0 0 1 0 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 2 2 2 2 0 0 1-2 2h-.09a1.65 1.65 0 0 0-1.51 1z" />
          </svg>
        </button>
        <div className="wctrl">
          <button type="button" className="wbtn" title="最小化" aria-label="最小化" onClick={() => { void perform("无法最小化窗口", () => getCurrentWindow().minimize()); }}>
            <svg aria-hidden="true" width="10" height="10" viewBox="0 0 10 10"><path d="M0 5 H10" stroke="currentColor" strokeWidth="1" /></svg>
          </button>
          <button type="button" className="wbtn" title={maximized ? "还原" : "最大化"} aria-label={maximized ? "还原" : "最大化"}
            onClick={() => { void perform("无法调整窗口", () => getCurrentWindow().toggleMaximize()); }}>
            {maximized ? <svg aria-hidden="true" width="10" height="10" viewBox="0 0 10 10"><path d="M2.5 2.5 H9.5 V9.5 H2.5 Z M2.5 2.5 V0.5 H0.5 V7.5 H2.5" fill="none" stroke="currentColor" strokeWidth="1" /></svg>
              : <svg aria-hidden="true" width="10" height="10" viewBox="0 0 10 10"><rect x="0.5" y="0.5" width="9" height="9" fill="none" stroke="currentColor" strokeWidth="1" /></svg>}
          </button>
          <button type="button" className="wbtn close" title="关闭" aria-label="关闭窗口" onClick={() => { void perform("无法关闭窗口", () => getCurrentWindow().close()); }}>
            <svg aria-hidden="true" width="10" height="10" viewBox="0 0 10 10"><path d="M0 0 L10 10 M10 0 L0 10" stroke="currentColor" strokeWidth="1" /></svg>
          </button>
        </div>
      </div>
      <p id="tab-help" className="sr-only">Ctrl+Shift+左右方向键移动到指定栏。左右方向键、Home、End 切换标签；Delete 关闭标签；Enter 进入文档。标签栏内可使用 Ctrl+T 新建、Ctrl+W 关闭、Ctrl+Tab 切换。</p>
    </div>
  );
}
