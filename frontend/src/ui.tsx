/** 通用界面组件：页头、弹窗、确认框、提示条、徽章、字段。 */

import {
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
  type CSSProperties,
} from 'react';
import { createPortal } from 'react-dom';

import { Icon, type IconName } from './icons';
import { pageWindow, PAGE_SIZES } from './pager-core.js';
import { currentTheme, toggleTheme, watchSystemTheme, type Theme } from './theme';

/** 明暗主题开关。
 *
 * 显示当前主题的反向图标：深色时给太阳，浅色时给月亮。
 * `showLabel` 在侧栏显示目标主题的文字，便于发现。
 * 点一次即固定用户的选择，之后不再跟随系统。
 */
export function ThemeToggle({
  className = '',
  showLabel = false,
}: {
  className?: string;
  showLabel?: boolean;
}) {
  const [theme, setTheme] = useState<Theme>(() => currentTheme());

  useEffect(
    () => watchSystemTheme((next) => setTheme(next)),
    [],
  );

  const label = theme === 'dark' ? '切换到浅色主题' : '切换到深色主题';
  return (
    <button
      type="button"
      className={`ghost${showLabel ? '' : ' icon-btn'} theme-toggle${className ? ` ${className}` : ''}`}
      title={label}
      aria-label={label}
      onClick={() => setTheme(toggleTheme())}
    >
      <Icon name={theme === 'dark' ? 'sun' : 'moon'} size={14} />
      {showLabel ? <span className="nav-label">{theme === 'dark' ? '浅色' : '深色'}</span> : null}
    </button>
  );
}


/** 提示气泡的定位与挂载。调用方决定触发元素与显示时机。
 *
 * 气泡用 fixed 定位挂到 body：不会被卡片的 overflow 裁切，也不会撑出横向滚动条。
 */
function useTipBubble(text: string, side: 'top' | 'bottom') {
  const ref = useRef<HTMLSpanElement>(null);
  const [bubble, setBubble] = useState<{
    left: number;
    top: number;
    placement: 'top' | 'bottom';
    width: number;
  } | null>(null);

  const show = () => {
    const node = ref.current;
    if (!node) return;
    const rect = node.getBoundingClientRect();
    const width = Math.min(268, window.innerWidth - 24);
    const left = Math.min(
      Math.max(rect.left + rect.width / 2, width / 2 + 12),
      window.innerWidth - width / 2 - 12,
    );
    const above = side === 'top' && rect.top > 96;
    setBubble({
      left,
      top: above ? rect.top - 8 : rect.bottom + 8,
      placement: above ? 'top' : 'bottom',
      width,
    });
  };

  const hide = () => setBubble(null);

  // 内容变为空时清掉旧气泡。否则下一次出现会沿用旧坐标。
  useEffect(() => {
    if (!text) setBubble(null);
  }, [text]);

  const node = bubble
    ? createPortal(
        <span
          className={`tip-bubble ${bubble.placement}`}
          style={{ left: bubble.left, top: bubble.top, maxWidth: bubble.width }}
          role="tooltip"
        >
          {text}
        </span>,
        document.body,
      )
    : null;

  return { ref, show, hide, node };
}

/** 提示气泡。`?` 由伪元素绘制，不污染父元素文本内容。 */
export function Tip({ text, side = 'top' }: { text: string; side?: 'top' | 'bottom' }) {
  const { ref, show, hide, node } = useTipBubble(text, side);
  return (
    <>
      <span
        ref={ref}
        className="tip"
        tabIndex={0}
        role="img"
        aria-label={text}
        onMouseEnter={show}
        onMouseLeave={hide}
        onFocus={show}
        onBlur={hide}
        onClick={(event) => event.preventDefault()}
      />
      {node}
    </>
  );
}

/** 悬停在任意内容上时显示气泡。`text` 为空时不包外壳，也不显示气泡。 */
export function HoverTip({
  text,
  side = 'top',
  children,
}: {
  text: string;
  side?: 'top' | 'bottom';
  children: React.ReactNode;
}) {
  const { ref, show, hide, node } = useTipBubble(text, side);
  const id = useId();
  if (!text) return <>{children}</>;
  return (
    <>
      <span
        ref={ref}
        className="hover-tip"
        tabIndex={0}
        aria-describedby={id}
        onMouseEnter={show}
        onMouseLeave={hide}
        onFocus={show}
        onBlur={hide}
        onClick={(event) => {
          // 触摸设备没有悬停。点一下也显示气泡。
          event.stopPropagation();
          show();
        }}
      >
        {children}
        <span id={id} className="sr-only">
          {text}
        </span>
      </span>
      {node}
    </>
  );
}

/** 分区页头：图标 + 标题 + 副标题，右侧放操作按钮。 */
export function PageHead({
  icon,
  title,
  sub,
  help,
  sticky,
  children,
}: {
  icon: IconName;
  title: string;
  sub?: string;
  help?: string;
  sticky?: boolean;
  children?: React.ReactNode;
}) {
  return (
    <div className={sticky ? 'page-head sticky' : 'page-head'}>
      <div className="lead">
        <div className="title">
          <Icon name={icon} size={17} />
          {title}
          {help ? <Tip text={help} side="bottom" /> : null}
        </div>
        {sub && <div className="sub">{sub}</div>}
      </div>
      {children && <div className="actions">{children}</div>}
    </div>
  );
}

function isTopmostOverlay(overlay: HTMLElement | null): boolean {
  if (!overlay) return false;
  const overlays = document.querySelectorAll('.modal-overlay');
  return overlays[overlays.length - 1] === overlay;
}

/** 只在最上层遮罩响应 Esc。嵌套弹窗按 Esc 时只关最里面一层。 */
export function useTopmostEscape(
  overlay: React.RefObject<HTMLDivElement | null>,
  onClose: () => void,
) {
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      // 全屏时由浏览器先退出全屏，不关闭弹窗。
      if (document.fullscreenElement) return;
      if (!isTopmostOverlay(overlay.current)) return;
      onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose, overlay]);
}

const FOCUSABLE_SELECTOR = [
  'a[href]',
  'button:not([disabled])',
  'input:not([disabled])',
  'select:not([disabled])',
  'textarea:not([disabled])',
  '[tabindex]:not([tabindex="-1"])',
].join(',');

/** 弹窗打开时聚焦内部控件，Tab 留在最上层弹窗内，关闭后恢复焦点。 */
export function useDialogFocus(
  overlay: React.RefObject<HTMLDivElement | null>,
  dialog: React.RefObject<HTMLDivElement | null>,
) {
  useEffect(() => {
    const root = dialog.current;
    if (!root) return;
    const previous = document.activeElement as HTMLElement | null;
    const focusables = () =>
      Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
        (node) => node.offsetParent !== null,
      );
    const initial = focusables().find((node) => !node.closest('.modal-head'));
    if (!root.contains(document.activeElement)) {
      (initial ?? focusables()[0] ?? root).focus({ preventScroll: true });
    }
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Tab') return;
      if (!isTopmostOverlay(overlay.current)) return;
      const nodes = focusables();
      if (nodes.length === 0) {
        event.preventDefault();
        return;
      }
      const active = document.activeElement;
      const index = nodes.indexOf(active as HTMLElement);
      if (index === -1) {
        event.preventDefault();
        nodes[event.shiftKey ? nodes.length - 1 : 0].focus();
        return;
      }
      if (event.shiftKey && index === 0) {
        event.preventDefault();
        nodes[nodes.length - 1].focus();
      } else if (!event.shiftKey && index === nodes.length - 1) {
        event.preventDefault();
        nodes[0].focus();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      if (previous && previous.isConnected) previous.focus({ preventScroll: true });
    };
  }, [overlay, dialog]);
}

/** 弹窗壳。遮罩点击与 Esc 都能关闭。 */
export function Modal({
  title,
  onClose,
  children,
  footer,
  className,
  actions,
  headMeta,
  hideFooter = false,
}: {
  title: string;
  onClose: () => void;
  children: React.ReactNode;
  footer?: React.ReactNode;
  className?: string;
  actions?: React.ReactNode;
  headMeta?: React.ReactNode;
  hideFooter?: boolean;
}) {
  const overlay = useRef<HTMLDivElement>(null);
  const dialog = useRef<HTMLDivElement>(null);
  useTopmostEscape(overlay, onClose);
  useDialogFocus(overlay, dialog);

  return (
    <div ref={overlay} className="modal-overlay" onClick={onClose}>
      <div
        ref={dialog}
        tabIndex={-1}
        className={['modal', className].filter(Boolean).join(' ')}
        role="dialog"
        aria-modal="true"
        aria-label={title}
        onClick={(event) => event.stopPropagation()}
      >
        <div className="modal-head">
          <div className="modal-head-left">
            <h3>{title}</h3>
            {headMeta ? <span className="modal-head-meta">{headMeta}</span> : null}
          </div>
          <div className="modal-head-right">
            {actions ? <div className="modal-head-actions">{actions}</div> : null}
            <button className="icon-btn" type="button" onClick={onClose} title="关闭" aria-label="关闭">
              <Icon name="close" size={15} />
            </button>
          </div>
        </div>
        <div className="modal-body">{children}</div>
        {hideFooter ? null : (
          <div className="modal-foot">
            {footer ?? (
              <button className="ghost" onClick={onClose}>
                关闭
              </button>
            )}
          </div>
        )}
      </div>
    </div>
  );
}

/** 侧边抽屉。遮罩点击与 Esc 都能关闭。 */
export function Drawer({
  title,
  onClose,
  children,
  footer,
}: {
  title: string;
  onClose: () => void;
  children: React.ReactNode;
  footer?: React.ReactNode;
}) {
  const overlay = useRef<HTMLDivElement>(null);
  useTopmostEscape(overlay, onClose);

  return (
    <div ref={overlay} className="modal-overlay drawer-overlay" onClick={onClose}>
      <div className="drawer" onClick={(event) => event.stopPropagation()}>
        <div className="modal-head">
          <h3>{title}</h3>
          <button className="icon-btn" onClick={onClose} aria-label="关闭">
            <Icon name="close" size={15} />
          </button>
        </div>
        <div className="drawer-body">{children}</div>
        <div className="modal-foot">
          {footer ?? (
            <button className="ghost" onClick={onClose}>
              关闭
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

/** 确认框。危险操作默认红色按钮。 */
export function Confirm({
  title,
  text,
  confirmText = '确认删除',
  tone = 'danger',
  busy,
  children,
  onCancel,
  onConfirm,
}: {
  title: string;
  text: string;
  confirmText?: string;
  tone?: 'danger' | 'primary';
  busy?: boolean;
  children?: React.ReactNode;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  return (
    <Modal
      title={title}
      onClose={onCancel}
      footer={
        <>
          <button className="ghost" onClick={onCancel} disabled={busy}>
            取消
          </button>
          <button
            className={tone === 'danger' ? 'danger' : ''}
            onClick={onConfirm}
            disabled={busy}
          >
            {busy ? '处理中…' : confirmText}
          </button>
        </>
      }
    >
      <p className="muted">{text}</p>
      {children}
    </Modal>
  );
}

/** 徽章。 */
export function Badge({ tone, children }: { tone: string; children: React.ReactNode }) {
  return <span className={`badge ${tone}`}>{children}</span>;
}

/** 卡片：标题 + 说明 + 右侧操作 + 内容。 */
export function Card({
  title,
  note,
  tip,
  actions,
  wide,
  className,
  children,
}: {
  title?: string;
  note?: string;
  tip?: string;
  actions?: React.ReactNode;
  wide?: boolean;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <div className={`card${wide ? ' wide' : ''}${className ? ` ${className}` : ''}`}>
      {(title || actions) && (
        <div className="card-head">
          <div className="card-head-text">
            {title && (
              <h2>
                {title}
                {tip ? <Tip text={tip} /> : null}
              </h2>
            )}
            {note ? <span className="muted">{note}</span> : null}
          </div>
          {actions ? <div className="card-actions">{actions}</div> : null}
        </div>
      )}
      {children}
    </div>
  );
}

/** 表单字段：标签 + 可选提示/说明 + 控件。 */
export function Field({
  label,
  hint,
  tip,
  className,
  children,
}: {
  label: string;
  hint?: string;
  tip?: string;
  className?: string;
  children: React.ReactNode;
}) {
  return (
    <div className={`field ${className ?? ''}`}>
      <label>
        {label}
        {tip ? <Tip text={tip} /> : null}
      </label>
      {children}
      {hint && <div className="hint">{hint}</div>}
    </div>
  );
}

/* 下拉菜单的几何参数；只在这里维护，CSS 不再重复写死。 */
const MENU_MAX_WIDTH = 320;
const MENU_MAX_HEIGHT = 280;
const MENU_MIN_DESCRIBED_WIDTH = 232;
const MENU_GAP = 6;
const MENU_MARGIN = 8;

/** 按按钮位置计算菜单的 fixed 定位。 */
function menuPosFor(
  rect: DOMRect,
  described: boolean,
  align: 'left' | 'right',
): CSSProperties {
  const viewportW = window.innerWidth;
  const viewportH = window.innerHeight;
  const spaceRight = viewportW - rect.left - MENU_MARGIN;
  const spaceLeft = rect.right - MENU_MARGIN;
  const spaceBelow = viewportH - rect.bottom - MENU_GAP;
  const spaceAbove = rect.top - MENU_GAP;
  const wantWidth = Math.max(rect.width, described ? MENU_MIN_DESCRIBED_WIDTH : 0);
  const maxPossibleWidth = Math.max(MENU_MARGIN * 2, viewportW - MENU_MARGIN * 2);
  // 宽控件（例如长文件名下拉）的菜单至少与控制同宽，最多不超过视口。
  const widthCap = Math.min(Math.max(MENU_MAX_WIDTH, rect.width), maxPossibleWidth);
  const minWidth = Math.min(wantWidth, widthCap);
  // 右侧放不下最小宽度时，改为与按钮右缘对齐，避免整体推到按钮左侧。
  const rightAligned =
    align === 'right' || (spaceRight < minWidth && spaceLeft > spaceRight);
  const availableWidth = rightAligned ? spaceLeft : spaceRight;
  const maxWidth = Math.max(minWidth, Math.min(widthCap, availableWidth));
  // 上下都放不下时选空间较大的一侧，并限制高度，保证末尾选项可达。
  const up = spaceBelow < MENU_MAX_HEIGHT && spaceAbove > spaceBelow;
  const maxHeight = Math.max(
    80,
    Math.min(MENU_MAX_HEIGHT, up ? spaceAbove : spaceBelow),
  );
  return {
    position: 'fixed',
    top: up ? 'auto' : rect.bottom + MENU_GAP,
    bottom: up ? viewportH - rect.top + MENU_GAP : 'auto',
    left: rightAligned ? 'auto' : Math.max(MENU_MARGIN, rect.left),
    right: rightAligned ? Math.max(MENU_MARGIN, viewportW - rect.right) : 'auto',
    minWidth,
    maxWidth,
    maxHeight,
  };
}

/** 两套菜单定位是否一致。一致时跳过状态更新，避免滚动时反复重绘。 */
function sameMenuPos(left: CSSProperties | null, right: CSSProperties): boolean {
  if (!left) return false;
  return (
    left.top === right.top &&
    left.bottom === right.bottom &&
    left.left === right.left &&
    left.right === right.right &&
    left.minWidth === right.minWidth &&
    left.maxWidth === right.maxWidth &&
    left.maxHeight === right.maxHeight
  );
}

/** 自绘下拉框。
 *
 * 原生 `<select>` 的样式受系统限制，各平台外观不一。这里用按钮 + 列表实现，
 * 换来统一的圆角、字重与明暗配色。键盘可用：方向键、Home、End、Enter、Esc。
 *
 * 选项列表不是输入框，值由调用方持有；本组件只负责显示与回调。
 */
export function Select({
  value,
  options,
  onChange,
  disabled,
  ariaLabel,
  describedBy,
  placeholder = '请选择',
  className = '',
  align = 'left',
  compact,
  width,
  title,
  searchable,
  searchPlaceholder = '搜索选项',
}: {
  value: string;
  options: { value: string; label: string; desc?: string }[];
  onChange: (next: string) => void;
  disabled?: boolean;
  ariaLabel?: string;
  /** 提示文本元素的 id，关联 `aria-describedby`。 */
  describedBy?: string;
  placeholder?: string;
  className?: string;
  /** 菜单相对按钮的对齐方向。右侧字段用 `right`，避免贴边溢出。 */
  align?: 'left' | 'right';
  /** 选项文字短时用固定窄宽，与紧凑数字框并列时不撑满整行。 */
  compact?: boolean;
  /** 固定宽度，数字为 px。设置后不再随父容器伸展。 */
  width?: number | string;
  /** 悬停提示。内容长时用。 */
  title?: string;
  /** 菜单顶部带搜索框，按选项名称与说明过滤。分组很多时用。 */
  searchable?: boolean;
  /** 搜索框占位文字。 */
  searchPlaceholder?: string;
}) {
  const id = useId();
  const rootRef = useRef<HTMLDivElement>(null);
  const btnRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLUListElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  const optionRefs = useRef<(HTMLLIElement | null)[]>([]);
  const typed = useRef({ text: '', at: 0 });
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  /** 可搜索菜单里的输入内容。只在菜单打开期间有意义。 */
  const [query, setQuery] = useState('');
  /** 菜单用 fixed 定位挂到 body，避免被表格/抽屉的滚动容器裁切。 */
  const [menuPos, setMenuPos] = useState<CSSProperties | null>(null);

  const selected = options.findIndex((option) => option.value === value);
  const described = options.some((option) => Boolean(option.desc));
  const needle = query.trim().toLowerCase();
  const filtered =
    searchable && needle !== ''
      ? options.filter((option) =>
          `${option.label} ${option.desc ?? ''}`.toLowerCase().includes(needle),
        )
      : options;

  const close = (focusButton = false) => {
    setOpen(false);
    // 聚焦时不滚动页面：点击下拉只应展开菜单，不应带着整页跳一下。
    if (focusButton) btnRef.current?.focus({ preventScroll: true });
  };

  /** 聚焦选项并只滚动菜单自身，不触达页面滚动位置。
   *
   * 可搜索菜单把焦点留在搜索框，只用滚动露出当前项。
   */
  const revealOption = (index: number) => {
    const list = listRef.current;
    const option = optionRefs.current[index];
    if (!list || !option) return;
    if (!searchable) option.focus({ preventScroll: true });
    const listRect = list.getBoundingClientRect();
    const optionRect = option.getBoundingClientRect();
    if (optionRect.top < listRect.top) {
      list.scrollTop -= listRect.top - optionRect.top;
    } else if (optionRect.bottom > listRect.bottom) {
      list.scrollTop += optionRect.bottom - listRect.bottom;
    }
  };

  const placeMenu = useCallback(() => {
    const rect = btnRef.current?.getBoundingClientRect();
    if (!rect) return;
    // 按钮完全滚出视口时关闭，避免菜单悬空。
    if (rect.bottom < 0 || rect.top > window.innerHeight) {
      setOpen(false);
      return;
    }
    const next = menuPosFor(rect, described, align);
    setMenuPos((prev) => (sameMenuPos(prev, next) ? prev : next));
  }, [align, described]);

  const openMenu = () => {
    if (disabled) return;
    const rect = btnRef.current?.getBoundingClientRect();
    if (!rect) return;
    setMenuPos(menuPosFor(rect, described, align));
    setActive(selected >= 0 ? selected : 0);
    setQuery('');
    setOpen(true);
  };

  // 打开后把焦点移到当前选项或搜索框。用 `open` 作依赖即可：列表刚挂载，ref 已就位。
  useEffect(() => {
    if (!open) return;
    if (searchable) {
      searchRef.current?.focus({ preventScroll: true });
    }
    revealOption(active);
  }, [open]);

  // 点击外部关闭。用 pointerdown，早于焦点转移，避免菜单先失焦再点不中。
  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node;
      if (!rootRef.current?.contains(target) && !menuRef.current?.contains(target)) {
        setOpen(false);
      }
    };
    document.addEventListener('pointerdown', onPointerDown);
    return () => document.removeEventListener('pointerdown', onPointerDown);
  }, [open]);

  // 页面滚动、窗口改尺寸或软键盘弹出时重新定位菜单。
  // 菜单自身滚动不算：长列表要能滚到底。
  // 窄屏聚焦搜索框会弹出软键盘，视口随之变色或滚动；此时关闭菜单会让
  // 下拉框一点开就消失。这里跟随按钮重新定位，只有按钮移出视口才关闭。
  useEffect(() => {
    if (!open) return;
    const onMove = (event?: Event) => {
      const target = event?.target as Node | undefined;
      const inside =
        rootRef.current?.contains(target ?? null) ||
        menuRef.current?.contains(target ?? null);
      if (event && inside) return;
      placeMenu();
    };
    const onResize = () => placeMenu();
    const viewport = window.visualViewport;
    window.addEventListener('resize', onResize);
    window.addEventListener('scroll', onMove, true);
    viewport?.addEventListener('resize', onResize);
    viewport?.addEventListener('scroll', onResize);
    return () => {
      window.removeEventListener('resize', onResize);
      window.removeEventListener('scroll', onMove, true);
      viewport?.removeEventListener('resize', onResize);
      viewport?.removeEventListener('scroll', onResize);
    };
  }, [open, placeMenu]);

  // 按钮被上方异步内容顶走时跟随移动，避免 fixed 菜单停在旧位置。
  useEffect(() => {
    if (!open) return;
    const anchor = btnRef.current;
    if (!anchor) return;
    let start = anchor.getBoundingClientRect();
    let frame = 0;
    const tick = () => {
      const current = anchor.getBoundingClientRect();
      if (
        Math.abs(current.top - start.top) > 1 ||
        Math.abs(current.left - start.left) > 1 ||
        current.width !== start.width
      ) {
        start = current;
        placeMenu();
      }
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [open, placeMenu]);

  const move = (next: number) => {
    const count = filtered.length;
    if (!count) return;
    const index = ((next % count) + count) % count;
    setActive(index);
    revealOption(index);
  };

  const choose = (index: number) => {
    const option = filtered[index];
    if (!option) return;
    onChange(option.value);
    close(true);
  };

  /** 输入过滤词：回到第一条，并从列表顶部看起。 */
  const searchOptions = (next: string) => {
    setQuery(next);
    setActive(0);
    if (listRef.current) listRef.current.scrollTop = 0;
  };

  const onMenuKeyDown = (event: React.KeyboardEvent<HTMLElement>) => {
    if (searchable) {
      switch (event.key) {
        case 'ArrowDown':
          event.preventDefault();
          move(active + 1);
          return;
        case 'ArrowUp':
          event.preventDefault();
          move(active - 1);
          return;
        case 'Enter':
          event.preventDefault();
          choose(active);
          return;
        case 'Escape':
          event.preventDefault();
          event.stopPropagation();
          close(true);
          return;
        case 'Tab':
          // 菜单挂在 body 末尾；先把焦点还给按钮，默认 Tab 才会落到下一个字段。
          close(true);
          return;
        default:
          // 其余按键留给搜索框，不抢方向键以外的输入。
          return;
      }
    }

    switch (event.key) {
      case 'ArrowDown':
        event.preventDefault();
        move(active + 1);
        return;
      case 'ArrowUp':
        event.preventDefault();
        move(active - 1);
        return;
      case 'Home':
        event.preventDefault();
        move(0);
        return;
      case 'End':
        event.preventDefault();
        move(options.length - 1);
        return;
      case 'Enter':
      case ' ':
        event.preventDefault();
        choose(active);
        return;
      case 'Escape':
        event.preventDefault();
        event.stopPropagation();
        close(true);
        return;
      case 'Tab':
        // 菜单挂在 body 末尾；先把焦点还给按钮，默认 Tab 才会落到下一个字段。
        close(true);
        return;
      default:
        break;
    }

    // 键入首字跳转。中文与英文都用 `startsWith`，700 ms 内连续输入算一次查询。
    if (event.key.length === 1 && !event.metaKey && !event.ctrlKey && !event.altKey) {
      const now = Date.now();
      typed.current.text =
        now - typed.current.at > 700 ? event.key : typed.current.text + event.key;
      typed.current.at = now;
      const query = typed.current.text.toLowerCase();
      const start = active >= 0 ? active : 0;
      for (let step = 0; step < options.length; step += 1) {
        const index = (start + step) % options.length;
        if (options[index].label.toLowerCase().startsWith(query)) {
          event.preventDefault();
          move(index);
          return;
        }
      }
    }
  };

  return (
    <div
      ref={rootRef}
      className={`select${compact || width !== undefined ? ' compact' : ''}${open ? ' open' : ''}${className ? ` ${className}` : ''}`}
      style={width !== undefined ? { width } : undefined}
    >
      <button
        ref={btnRef}
        type="button"
        className="select-btn"
        role="combobox"
        aria-controls={`${id}-menu`}
        aria-expanded={open}
        aria-haspopup="listbox"
        aria-label={ariaLabel}
        aria-describedby={describedBy}
        title={title}
        disabled={disabled}
        onClick={() => (open ? close(true) : openMenu())}
        onKeyDown={(event) => {
          if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
            event.preventDefault();
            openMenu();
          }
        }}
      >
        <span className={`select-value${selected < 0 ? ' placeholder' : ''}`}>
          {selected >= 0 ? options[selected].label : placeholder}
        </span>
        <Icon name="down" size={14} className="chev" />
      </button>

      {open &&
        menuPos &&
        createPortal(
          <div
            ref={menuRef}
            id={`${id}-menu`}
            className={`select-menu${searchable ? ' searchable' : ''}`}
            style={menuPos}
            onKeyDown={onMenuKeyDown}
          >
            {searchable && (
              <input
                ref={searchRef}
                className="select-search"
                role="combobox"
                aria-label={searchPlaceholder}
                aria-controls={`${id}-list`}
                aria-expanded={true}
                aria-activedescendant={
                  filtered[active] ? `${id}-opt-${active}` : undefined
                }
                placeholder={searchPlaceholder}
                value={query}
                autoComplete="off"
                onChange={(event) => searchOptions(event.target.value)}
              />
            )}
            <ul
              ref={listRef}
              id={`${id}-list`}
              className="select-list"
              role="listbox"
              aria-label={ariaLabel}
            >
              {filtered.map((option, index) => (
                <li
                  key={option.value}
                  id={`${id}-opt-${index}`}
                  ref={(node) => {
                    optionRefs.current[index] = node;
                  }}
                  role="option"
                  aria-selected={option.value === value}
                  tabIndex={-1}
                  className={`select-option${option.desc ? ' has-desc' : ''}${
                    option.value === value ? ' selected' : ''
                  }${searchable && index === active ? ' active' : ''}`}
                  onFocus={() => setActive(index)}
                  onMouseEnter={() => {
                    if (searchable) setActive(index);
                  }}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => choose(index)}
                >
                  <span className="select-check" aria-hidden="true">
                    {option.value === value ? <Icon name="check" size={14} /> : null}
                  </span>
                  <span className="select-text">
                    <span className="select-label">{option.label}</span>
                    {option.desc ? <span className="select-desc">{option.desc}</span> : null}
                  </span>
                </li>
              ))}
              {filtered.length === 0 && (
                <li className="select-empty" role="presentation">
                  没有匹配的选项
                </li>
              )}
            </ul>
          </div>,
          document.body,
        )}
    </div>
  );
}

/** 数字输入框：右侧一列加大号的加减按钮。
 *
 * 原生 `type=number` 的上下箭头很小，鼠标不好点。这里保留原生输入行为
 * （键盘、滚轮、校验），右侧叠加 56 px 横排加减列，每键 28 × 32 px。
 * 按钮 `tabIndex=-1`，不打断键盘输入；`onMouseDown` 阻止焦点离开输入框。
 */
export function NumberBox({
  value,
  onChange,
  min,
  max,
  step = 1,
  ariaLabel,
  title,
  placeholder,
  disabled,
  className = '',
}: {
  value: string | number;
  onChange: (next: string) => void;
  min?: number;
  max?: number;
  step?: number;
  ariaLabel?: string;
  title?: string;
  placeholder?: string;
  disabled?: boolean;
  className?: string;
}) {
  const bump = (direction: 1 | -1) => {
    if (disabled) return;
    const current = Number(value);
    const base = Number.isFinite(current) ? current : (min ?? 0);
    let next = base + direction * step;
    // 小数步长（如 0.05）会留下 0.30000000000000004。
    next = Math.round(next * 1e6) / 1e6;
    if (min !== undefined) next = Math.max(min, next);
    if (max !== undefined) next = Math.min(max, next);
    onChange(String(next));
  };

  return (
    <div className={`num-box${className ? ` ${className}` : ''}`}>
      <input
        className="num-input"
        type="number"
        value={value}
        min={min}
        max={max}
        step={step}
        aria-label={ariaLabel}
        title={title}
        placeholder={placeholder}
        disabled={disabled}
        onChange={(event) => onChange(event.target.value)}
      />
      <div className="num-steps">
        <button
          type="button"
          tabIndex={-1}
          aria-label="减少"
          title="减少"
          disabled={disabled}
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => bump(-1)}
        >
          <Icon name="minus" size={13} />
        </button>
        <button
          type="button"
          tabIndex={-1}
          aria-label="增加"
          title="增加"
          disabled={disabled}
          onMouseDown={(event) => event.preventDefault()}
          onClick={() => bump(1)}
        >
          <Icon name="plus" size={13} />
        </button>
      </div>
    </div>
  );
}

/** 简洁数字输入。编辑期间保留原始文本，失焦后才回退到有效值。
 *
 * 与 `NumberBox` 的区别：没有加减按钮，外观与普通输入框一致。
 * 设置页与质量校验页使用它；需要步进按钮的页面继续用 `NumberBox`。
 */
export function NumberInput({
  value,
  min,
  max,
  step,
  ariaLabel,
  describedBy,
  title,
  placeholder,
  disabled,
  className = '',
  onChange,
}: {
  value: number;
  min?: number;
  max?: number;
  step?: number;
  ariaLabel?: string;
  /** 提示文本元素的 id，关联 `aria-describedby`。 */
  describedBy?: string;
  title?: string;
  placeholder?: string;
  disabled?: boolean;
  className?: string;
  onChange: (value: number) => void;
}) {
  const [text, setText] = useState(String(value));
  const [focused, setFocused] = useState(false);
  useEffect(() => {
    if (!focused) setText(String(value));
  }, [focused, value]);
  const commit = (raw: string) => {
    const parsed = Number(raw);
    if (raw.trim() === '' || !Number.isFinite(parsed)) return;
    let next = parsed;
    if (min !== undefined && next < min) next = min;
    if (max !== undefined && next > max) next = max;
    onChange(next);
  };
  return (
    <input
      className={`number-input${className ? ` ${className}` : ''}`}
      type="number"
      min={min}
      max={max}
      step={step}
      value={text}
      aria-label={ariaLabel}
      aria-describedby={describedBy}
      title={title}
      placeholder={placeholder}
      disabled={disabled}
      onFocus={() => setFocused(true)}
      onChange={(event) => {
        setText(event.target.value);
        commit(event.target.value);
      }}
      onBlur={() => {
        setFocused(false);
        const parsed = Number(text);
        if (text.trim() === '' || !Number.isFinite(parsed)) setText(String(value));
      }}
    />
  );
}

/** 日期与时间输入：左侧日历图标，整块可点。
 *
 * 支持 `showPicker` 且能隐藏原生小图标的浏览器，隐藏原生图标，改用左侧
 * 日历与整块点击；其余浏览器保留原生小图标作为入口。
 */
const PICKER_TYPES = ['date', 'time', 'datetime-local', 'month', 'week'] as const;
export type PickerInputType = (typeof PICKER_TYPES)[number];

/** 尝试打开原生选择器；失败时退回原生小图标。 */
export function openDatePicker(input: HTMLInputElement): void {
  if (!PICKER_TYPES.includes(input.type as PickerInputType)) return;
  if (input.disabled || input.readOnly) return;
  if (typeof input.showPicker !== 'function') return;
  try {
    input.showPicker();
  } catch (error) {
    // 已经打开时抛 InvalidStateError，忽略；其它错误说明浏览器拒绝程序化打开。
    if (!(error instanceof DOMException && error.name === 'InvalidStateError')) {
      document.documentElement.classList.remove('picker-custom');
    }
  }
}

export function DateInput({
  type,
  value,
  onChange,
  ariaLabel,
  title,
  disabled,
}: {
  type: PickerInputType;
  value: string;
  onChange: (next: string) => void;
  ariaLabel?: string;
  title?: string;
  disabled?: boolean;
}) {
  const inputRef = useRef<HTMLInputElement>(null);

  const open = (event: React.MouseEvent<HTMLDivElement>) => {
    // 阻止冒泡：抽屉与弹窗会在容器上 stopPropagation。
    event.stopPropagation();
    const input = inputRef.current;
    if (!input) return;
    // 点在边框等外壳区域时，阻止 label 再向 input 转发一次 click。
    if (event.target !== input) event.preventDefault();
    input.focus({ preventScroll: true });
    openDatePicker(input);
  };

  return (
    <div className={`date-field date-${type}`} onClick={open}>
      <Icon name="calendar" size={15} />
      <input
        ref={inputRef}
        type={type}
        value={value}
        aria-label={ariaLabel}
        title={title}
        disabled={disabled}
        onChange={(event) => onChange(event.target.value)}
      />
    </div>
  );
}

/** 空状态。可带一个恢复动作。 */
export function Empty({
  text,
  icon = 'file',
  action,
}: {
  text: string;
  icon?: IconName;
  action?: React.ReactNode;
}) {
  return (
    <div className="empty">
      <Icon name={icon} size={20} />
      <span>{text}</span>
      {action ? <div className="empty-action">{action}</div> : null}
    </div>
  );
}

/** 数据加载占位。默认是一张卡片，`compact` 用于卡片或标签页内部。 */
export function Loading({
  text = '加载中…',
  compact = false,
}: {
  text?: string;
  compact?: boolean;
}) {
  return (
    <div className={`loading${compact ? ' compact' : ''}`} role="status" aria-live="polite">
      <span className="loading-spinner" aria-hidden="true" />
      <span>{text}</span>
    </div>
  );
}

/** 开关。 */
export function Switch({
  checked,
  onChange,
  disabled,
  label,
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  label?: string;
}) {
  return (
    <label className="switch">
      <input
        type="checkbox"
        checked={checked}
        disabled={disabled}
        aria-label={label}
        onChange={(event) => onChange(event.target.checked)}
      />
      <span />
    </label>
  );
}

/** 质量三态：继承 / 必检 / 免检。 */
export type QualityChoiceMode = '' | 'on' | 'off';

const QUALITY_DESCRIPTIONS: Record<QualityChoiceMode, string> = {
  '': '跟随上层设置。上层免检时，本层也免检。',
  on: '本层必须检测，可覆盖上层的免检。',
  off: '本层免检，不参与质量检测。更具体的频道仍可设为必检。',
};

export function QualityChoice({
  value,
  onChange,
  disabled,
  describedBy,
  descriptions,
}: {
  value: QualityChoiceMode;
  onChange: (next: QualityChoiceMode) => void;
  disabled?: boolean;
  describedBy?: string;
  /** 覆盖当前选项的说明。缺项用默认说明。 */
  descriptions?: Partial<Record<QualityChoiceMode, string>>;
}) {
  const name = useId();
  const hintId = useId();
  const options: { value: QualityChoiceMode; label: string }[] = [
    { value: '', label: '继承' },
    { value: 'on', label: '必检' },
    { value: 'off', label: '免检' },
  ];
  const hint = descriptions?.[value] ?? QUALITY_DESCRIPTIONS[value];
  return (
    <div className="quality-choice-wrap">
      <fieldset
        className="quality-choice"
        disabled={disabled}
        aria-describedby={describedBy ? `${describedBy} ${hintId}` : hintId}
      >
        <legend className="sr-only">质量检测</legend>
        {options.map((option) => (
          <label
            key={option.value}
            className={`quality-choice-item${value === option.value ? ' active' : ''}`}
          >
            <input
              type="radio"
              name={name}
              checked={value === option.value}
              onChange={() => onChange(option.value)}
            />
            <span>{option.label}</span>
          </label>
        ))}
      </fieldset>
      <p className="hint quality-choice-hint" id={hintId}>
        {hint}
      </p>
    </div>
  );
}

/** 提示条。`kind` 为 `ok` 或 `err`。返回的 `ok`/`err` 回调身份稳定。 */
export function useToast() {
  const [toast, setToast] = useState<{ kind: 'ok' | 'err'; text: string } | null>(null);

  useEffect(() => {
    if (!toast) return;
    const timer = window.setTimeout(() => setToast(null), 2600);
    return () => window.clearTimeout(timer);
  }, [toast]);

  const ok = useCallback((text: string) => setToast({ kind: 'ok', text }), []);
  const err = useCallback((text: string) => setToast({ kind: 'err', text }), []);

  const node = toast ? (
    <div
      className={`toast ${toast.kind}`}
      role={toast.kind === 'err' ? 'alert' : 'status'}
      aria-live={toast.kind === 'err' ? 'assertive' : 'polite'}
    >
      {toast.text}
    </div>
  ) : null;

  return { node, ok, err };
}

/** 列表分页状态：每页条数、当前页与当前页行。 */
export function usePagedList<T>(
  items: T[],
  options: { initialSize?: number; resetKey?: string | number | boolean | null } = {},
) {
  const { initialSize = 50, resetKey = null } = options;
  const [state, setState] = useState({ page: 0, pageSize: initialSize, resetKey });
  let active = state;
  // 筛选条件变化时，在本次渲染就回到第 1 页，避免先闪出旧页数据。
  if (state.resetKey !== resetKey) {
    active = { ...state, page: 0, resetKey };
    setState(active);
  }
  const view = pageWindow(items.length, active.page, active.pageSize);
  // 列表变短后当前页可能越界，收到最后一页。
  if (view.page !== active.page) {
    active = { ...active, page: view.page };
    setState(active);
  }
  const setPage = useCallback((next: number) => {
    setState((current) => ({ ...current, page: next }));
  }, []);
  const setPageSize = useCallback((next: number) => {
    setState((current) => ({ ...current, pageSize: next, page: 0 }));
  }, []);

  return {
    page: view.page,
    pages: view.pages,
    pageSize: active.pageSize,
    setPage,
    setPageSize,
    rows: items.slice(view.start, view.end),
    total: items.length,
    start: view.start,
    end: view.end,
  };
}

/** 列表分页条。超过一页时显示；否则不占空间。 */
export function ListPager({
  total,
  page,
  pageSize,
  onPage,
  onPageSize,
  summary,
  pageSizes = PAGE_SIZES,
}: {
  total: number;
  page: number;
  pageSize: number;
  onPage: (page: number) => void;
  onPageSize: (size: number) => void;
  summary?: React.ReactNode;
  pageSizes?: number[];
}) {
  const view = pageWindow(total, page, pageSize);
  const smallest = Math.min(...pageSizes);
  // 列表很短且已用最小每页条数时不占空间。否则保留分页条，让用户能改回较小条数。
  if (total === 0 || (total <= pageSize && pageSize <= smallest)) return null;
  const showNav = view.pages > 1;
  const from = total === 0 ? 0 : view.start + 1;
  return (
    <div className="table-pager">
      <span className="muted">{summary ?? `共 ${total} 条`}</span>
      <div className="pager-actions" role="group" aria-label="分页">
        {showNav && (
          <span className="muted pager-range">
            第 {view.page + 1} / {view.pages} 页 · {from}–{view.end}
          </span>
        )}
        {showNav && (
          <button
            className="ghost"
            disabled={view.page === 0}
            onClick={() => onPage(view.page - 1)}
            aria-label="上一页"
          >
            上一页
          </button>
        )}
        {showNav && (
          <button
            className="ghost"
            disabled={view.page >= view.pages - 1}
            onClick={() => onPage(view.page + 1)}
            aria-label="下一页"
          >
            下一页
          </button>
        )}
        <span className="pager-size">
          <span className="muted">每页</span>
          <Select
            aria-label="每页条数"
            value={String(pageSize)}
            options={pageSizes.map((size) => ({
              value: String(size),
              label: `${size} 条`,
            }))}
            onChange={(next) => onPageSize(Number(next))}
            compact
            width={88}
          />
        </span>
      </div>
    </div>
  );
}
