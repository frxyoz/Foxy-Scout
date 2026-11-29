import { KeyboardEvent, SelectHTMLAttributes, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import "./select.css";

type Option = { value: string; label: string; group: string; disabled: boolean };

// Keep the standard form value and label association, but handle every user
// opening ourselves so the operating system never presents its select menu.
export function Select(props: SelectHTMLAttributes<HTMLSelectElement>) {
  const id = useId();
  const trigger = useRef<HTMLSelectElement>(null);
  const popup = useRef<HTMLDivElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
  const [options, setOptions] = useState<Option[]>([]);
  const [query, setQuery] = useState("");
  const [category, setCategory] = useState("All");
  const [name, setName] = useState("options");
  const [position, setPosition] = useState({ left: 8, top: 8, width: 260, maxHeight: 360, above: false });
  const categories = [...new Set(options.map(option => option.group).filter(Boolean))];
  const terms = query.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const matches = options.filter(option => (query || category === "All" || option.group === category)
    && terms.every(term => `${option.label} ${option.value} ${option.group}`.toLowerCase().includes(term)));
  const wide = categories.length > 0 || options.length > 16;
  const searchable = options.length > 8 || categories.length > 0;
  const selected = String(props.value ?? "");
  function close(restoreFocus = true) {
    setOpen(false);
    if (restoreFocus) trigger.current?.focus();
  }
  function show(initialQuery = "") {
    const element = trigger.current;
    if (!element || props.disabled) return;
    element.focus();
    setName(props["aria-label"] || element.labels?.[0]?.firstChild?.textContent?.trim() || "options");
    setOptions([...element.options].map(option => ({ value: option.value, label: option.label,
      group: option.dataset.group || "", disabled: option.disabled })));
    setQuery(initialQuery); setCategory("All"); setOpen(true);
  }
  function choose(option: Option) {
    if (option.disabled || !trigger.current) return;
    trigger.current.value = option.value;
    trigger.current.dispatchEvent(new Event("change", { bubbles: true }));
    close();
  }
  useLayoutEffect(() => {
    if (!open) return;
    function place() {
      const rect = trigger.current?.getBoundingClientRect();
      if (!rect) return;
      const width = Math.min(wide ? 600 : Math.max(rect.width, 260), window.innerWidth - 16);
      const below = window.innerHeight - rect.bottom - 12;
      const above = rect.top - 12;
      const opensAbove = below < Math.min(390, above);
      const height = Math.min(390, opensAbove ? above : below, window.innerHeight - 16);
      setPosition({ width, left: Math.max(8, Math.min(rect.left, window.innerWidth - width - 8)),
        top: opensAbove ? rect.top - 6 : rect.bottom + 6, maxHeight: height, above: opensAbove });
    }
    place();
    const dismissOnScroll = (event: Event) => {
      if (!popup.current?.contains(event.target as Node)) place();
    };
    const outside = (event: PointerEvent) => {
      if (!popup.current?.contains(event.target as Node) && event.target !== trigger.current) close(false);
    };
    window.addEventListener("resize", place);
    document.addEventListener("scroll", dismissOnScroll, true);
    document.addEventListener("pointerdown", outside);
    return () => {
      window.removeEventListener("resize", place);
      document.removeEventListener("scroll", dismissOnScroll, true);
      document.removeEventListener("pointerdown", outside);
    };
  }, [open, wide]);
  useEffect(() => {
    if (!open) return;
    if (searchable) search.current?.focus({ preventScroll: true });
    else popup.current?.querySelector<HTMLElement>('[aria-selected="true"]:not(:disabled), [role="option"]:not(:disabled)')?.focus({ preventScroll: true });
  }, [open, searchable]);
  useEffect(() => { if (props.disabled) setOpen(false); }, [props.disabled]);
  function navigate(event: KeyboardEvent<HTMLDivElement>) {
    event.stopPropagation();
    if (event.key === "Escape") { event.preventDefault(); close(); return; }
    if (event.key === "Tab") { close(); return; }
    const items = [...(popup.current?.querySelectorAll<HTMLButtonElement>('[role="option"]:not(:disabled)') || [])];
    const index = items.indexOf(document.activeElement as HTMLButtonElement);
    let next: number | undefined;
    const columns = wide && window.innerWidth > 520 ? 2 : 1;
    if (event.key === "ArrowDown") next = index < 0 ? 0 : (index + columns) % items.length;
    if (event.key === "ArrowUp") next = index < 0 ? items.length - 1 : (index - columns + items.length) % items.length;
    if (event.key === "ArrowRight" && index >= 0) next = (index + 1) % items.length;
    if (event.key === "ArrowLeft" && index >= 0) next = (index - 1 + items.length) % items.length;
    if (event.key === "Home" && index >= 0) next = 0;
    if (event.key === "End" && index >= 0) next = items.length - 1;
    if (next !== undefined && items[next]) { event.preventDefault(); items[next].focus(); }
  }
  const portalRoot = trigger.current?.closest("dialog, .header-actions") || document.body;
  return <>
    <select {...props} ref={trigger} className={`scout-select ${props.className || ""}`} aria-expanded={open} aria-controls={open ? id : undefined}
      onPointerDown={event => { event.preventDefault(); if (open) close(); else show(); }}
      onMouseDown={event => event.preventDefault()} onClick={event => event.preventDefault()}
      onKeyDown={event => {
        if (event.altKey && ["ArrowDown", "ArrowUp"].includes(event.key)) {
          event.preventDefault(); event.stopPropagation(); show(); return;
        }
        if (event.key === "Tab" || (event.key === "Escape" && !open) || event.metaKey || event.ctrlKey || event.altKey) return;
        event.preventDefault(); event.stopPropagation();
        if (event.key === "Escape") close();
        else if (["Enter", " ", "ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) show();
        else if (event.key.length === 1 && !event.metaKey && !event.ctrlKey && !event.altKey) show(event.key);
      }} />
    {open && createPortal(<div ref={popup} className={`select-popup${wide ? " select-popup-wide" : ""}`} style={{ left: position.left, top: position.top, width: position.width, maxHeight: position.maxHeight, transform: position.above ? "translateY(-100%)" : undefined }}
      data-scout-menu onKeyDown={navigate}>
      <div className="select-menu-heading"><strong>{name}</strong><span>{matches.length} options</span></div>
      {searchable && <input ref={search} type="search" aria-label={`Search ${name.toLowerCase()} options`} placeholder="Type to find an option..."
        value={query} onChange={event => setQuery(event.target.value)} />}
      <div className={`select-menu-body${categories.length ? " select-menu-categorized" : ""}`}>
        {categories.length > 0 && <nav aria-label="Column categories" className="select-categories">
          {["All", ...categories].map(group => <button key={group} type="button" aria-pressed={!query && category === group}
            onClick={() => { setCategory(group); setQuery(""); }}>{group}</button>)}
        </nav>}
        <div id={id} role="listbox" aria-label={`${name} options`} className="select-options">
          {matches.map(option => <button key={option.value} type="button" role="option" data-value={option.value}
            aria-selected={selected === option.value} disabled={option.disabled} onClick={() => choose(option)}>
            <span className="select-check" aria-hidden="true">{selected === option.value && <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.7"><path d="m3 8 3 3 7-7"/></svg>}</span>
            <span>{option.label}</span>
          </button>)}
          {!matches.length && <p className="select-empty" role="status">No matching options. Try another search.</p>}
        </div>
      </div>
    </div>, portalRoot)}
  </>;
}
