import { useNavigate } from "@tanstack/react-router";
import { useEffect, useId, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import i18n from "../../i18n";
import { paletteSearch, type PaletteItem } from "../../ipc";
import { useGuard } from "../../lib/guard";
import { useUI } from "../../stores/ui";
import { Dialog, DialogContent, DialogTitle } from "../ui/dialog";
import { Input } from "../ui/input";
import { SectionLabel } from "./PageHeader";
import { NAV_ALL } from "./nav";

/// ⌘K command palette. A modal `Dialog` (focus trap, Escape, focus return,
/// inert page behind the scrim) presenting a combobox over a listbox.
export function Palette() {
  const { t } = useTranslation();
  const { paletteOpen, paletteQuery, setPaletteQuery, closePalette } = useUI();
  const [items, setItems] = useState<PaletteItem[]>([]);
  const [failed, setFailed] = useState(false);
  const [active, setActive] = useState(0);
  const navigate = useNavigate();
  const guard = useGuard();
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const listId = useId();
  const optionId = (i: number) => `${listId}-${i}`;

  // WebView2 does not reliably honor `autoFocus` on a freshly mounted node;
  // without focus the user's typing goes nowhere. Explicitly grab it.
  useEffect(() => {
    if (!paletteOpen) return;
    const id = setTimeout(() => inputRef.current?.focus(), 0);
    return () => clearTimeout(id);
  }, [paletteOpen]);

  // A fresh open always starts on the first row.
  useEffect(() => {
    if (paletteOpen) setActive(0);
  }, [paletteOpen]);

  // Debounced search. `cancellableInvoke` handles the generation guard so a
  // late-resolving older response (or an unmount) can never overwrite a newer
  // one — the canonical pattern used for every ad-hoc async into local state
  // in this codebase. Errors are distinguished from supersession: a genuine
  // IPC failure that's still the current generation surfaces as "search
  // failed" so the user isn't left staring at "no matches" with no clue.
  useEffect(() => {
    if (!paletteOpen) return;
    const id = setTimeout(async () => {
      const g = guard.start();
      try {
        const value = await paletteSearch(paletteQuery);
        if (!guard.isCurrent(g)) return;
        setItems(value);
        setFailed(false);
        setActive(0);
      } catch {
        if (!guard.isCurrent(g)) return;
        setFailed(true);
      }
    }, 60);
    return () => clearTimeout(id);
  }, [paletteQuery, paletteOpen, guard]);

  // Nav entries are synthesized from the shared nav source (same list the
  // rail renders) — translated here, filtered client-side alongside the
  // backend results. The backend only knows data items (provider/session/
  // skill); nav labels live frontend-side so they stay i18n'd and in sync
  // with the route table.
  const navItems = useMemo<PaletteItem[]>(() => {
    const q = paletteQuery.trim().toLowerCase();
    return NAV_ALL.filter((n) => !q || t(n.labelKey).toLowerCase().includes(q)).map(
      (n) => ({ kind: "nav", label: t(n.labelKey), detail: null, target: n.path }),
    );
  }, [paletteQuery, t]);

  // group items by kind for section headers. `flat` is the RENDER order —
  // the keyboard handler must index the SAME array or the highlighted row
  // and the Enter target desync whenever the backend order differs from the
  // section grouping.
  const flat = useMemo(() => {
    const grouped = [...navItems, ...items].reduce<Record<string, PaletteItem[]>>(
      (acc, it) => {
        (acc[it.kind] ??= []).push(it);
        return acc;
      },
      {},
    );
    const rows: { item: PaletteItem; section: string }[] = [];
    for (const kind of ["nav", "provider", "session", "skill"]) {
      for (const it of grouped[kind] ?? []) rows.push({ item: it, section: kind });
    }
    return rows;
  }, [navItems, items]);

  // Keep the highlighted row inside the scroll viewport as arrows move past
  // the visible edge.
  useEffect(() => {
    listRef.current
      ?.querySelector('[data-active="true"]')
      ?.scrollIntoView({ block: "nearest" });
  }, [active, flat.length]);

  useEffect(() => {
    if (!paletteOpen) return;
    function onKey(e: KeyboardEvent) {
      if (e.key === "ArrowDown") {
        e.preventDefault();
        setActive((i) =>
          flat.length === 0 ? 0 : Math.min(flat.length - 1, i + 1),
        );
      } else if (e.key === "ArrowUp") {
        e.preventDefault();
        setActive((i) => Math.max(0, i - 1));
      } else if (e.key === "Enter") {
        // IME composing (Chinese/Japanese input): the Enter that confirms a
        // composition must NOT trigger navigation — it would clear the query
        // and jump the user mid-typing. keyCode 229 backs up WebKit, where
        // compositionend can fire before keydown leaves isComposing true.
        if (e.isComposing || e.keyCode === 229) return;
        e.preventDefault();
        const target = flat[active]?.item.target;
        if (target) {
          navigate({ to: target });
          closePalette();
        }
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [paletteOpen, flat, active, navigate, closePalette]);

  return (
    <Dialog open={paletteOpen} onOpenChange={(open) => !open && closePalette()}>
      <DialogContent
        size="lg"
        anchor="top"
        hideClose
        aria-describedby={undefined}
        className="w-[560px] max-w-[calc(100vw-2rem)] overflow-hidden bg-overlay p-0"
      >
        <DialogTitle className="sr-only">{t("palette.title")}</DialogTitle>
        <div className="border-b border-border px-3.5">
          <Input
            ref={inputRef}
            autoFocus
            size="md"
            role="combobox"
            aria-expanded={paletteOpen}
            aria-controls={listId}
            aria-autocomplete="list"
            aria-activedescendant={flat[active] ? optionId(active) : undefined}
            spellCheck={false}
            value={paletteQuery}
            onChange={(e) => setPaletteQuery(e.target.value)}
            placeholder={t("palette.placeholder")}
            prefix={<span className="text-accent">{">"}</span>}
            className="h-11 border-0 bg-transparent px-0"
          />
        </div>
        <div
          ref={listRef}
          id={listId}
          role="listbox"
          aria-label={t("palette.placeholder")}
          className="max-h-[60vh] overflow-auto scroll py-1.5"
        >
          {flat.length === 0 && (
            <div className="px-3.5 py-3 text-sm text-subtle">
              {failed ? t("palette.searchFailed") : t("palette.noMatches")}
            </div>
          )}
          {flat.map((row, i) => {
            const prevSection = i > 0 ? flat[i - 1].section : null;
            const showHeader = row.section !== prevSection;
            const isActive = i === active;
            return (
              <div key={`${row.section}-${i}`} role="presentation">
                {showHeader && (
                  <SectionLabel aria-hidden="true" className="px-3.5 pt-2 pb-1">
                    {labelFor(row.section)}
                  </SectionLabel>
                )}
                <button
                  type="button"
                  id={optionId(i)}
                  role="option"
                  aria-selected={isActive}
                  tabIndex={-1}
                  onMouseEnter={() => setActive(i)}
                  onClick={() => {
                    navigate({ to: row.item.target });
                    closePalette();
                  }}
                  className={
                    "brackets-state mx-1.5 flex w-[calc(100%-0.75rem)] items-center px-2.5 py-1.5 text-left text-sm transition-[color,box-shadow] duration-fast focus-visible:shadow-focus " +
                    (isActive ? "text-accent font-medium" : "text-muted hover:text-fg")
                  }
                  data-active={isActive || undefined}
                >
                  {/* The label/detail pair rides in one full-width inner row:
                      `brackets-state`'s [ ] pseudo-elements are themselves flex
                      items, so putting them alongside label+detail under
                      `justify-between` pushed the label toward the middle and
                      left every row starting at a different x. The inner
                      wrapper owns the between-layout; the brackets pin to the
                      row's two edges. */}
                  <span className="flex min-w-0 flex-1 items-center justify-between gap-3">
                    <span className="truncate">{row.item.label}</span>
                    {row.item.detail && (
                      <span className="shrink-0 text-2xs text-subtle">
                        {row.item.detail}
                      </span>
                    )}
                  </span>
                </button>
              </div>
            );
          })}
        </div>
      </DialogContent>
    </Dialog>
  );
}

function labelFor(kind: string): string {
  // Module-level (no hooks) → use the global instance; sections re-render on
  // language change via the parent's useTranslation.
  return (
    {
      nav: i18n.t("palette.navigation"),
      provider: i18n.t("nav.providers"),
      session: i18n.t("nav.sessions"),
      skill: i18n.t("nav.skills"),
    }[kind] ?? kind
  );
}
