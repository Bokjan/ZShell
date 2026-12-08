import { useEffect, useRef, useState, type InputHTMLAttributes, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import type { i18n as I18n } from "i18next";

import { englishLookup, type Catalog, type EnglishLookup } from "../../lib/englishText";
import { nextFieldText } from "../../lib/fieldText";
import { wholeNumber } from "../../lib/format";
import { isComposing } from "../../lib/platform";
import { useSettings } from "../../hooks/settings";
import { SpinInput } from "../SpinInput";
import { useLatest } from "../../hooks/latest";
import { Field } from "../Field";

/**
 * The text of a field showing a stored `value`, which can also change in another window: a
 * new value replaces the text, but not an edit that isn't saved yet (see `nextFieldText`).
 */
export function useFieldText(value: string, same?: (text: string, value: string) => boolean) {
  const [text, setText] = useState(value);
  const previous = useRef(value);
  const sameRef = useLatest(same);
  useEffect(() => {
    const before = previous.current;
    previous.current = value;
    setText((current) => nextFieldText(current, before, value, sameRef.current));
  }, [value]);
  return [text, setText] as const;
}

/** The sections in the order they appear, for the navigation; each is titled `settings.<id>`. */
export const SECTIONS = [
  "appearance",
  "terminal",
  "mouseAndClipboard",
  "tabs",
  "sidebar",
  "power",
  "files",
  "proxies",
  "knownHosts",
  "security",
  "zmodem",
  "logs",
  "shortcuts",
] as const;
export type SectionId = (typeof SECTIONS)[number];

/** How far below the top of the content a section's title counts as scrolled to. */
export const SECTION_REACHED = 24;

/** A section of the settings, which the navigation scrolls to. */
export function Section({ id, children }: { id: SectionId; children: ReactNode }) {
  const { t } = useTranslation();
  return (
    <section data-section={id}>
      <h3>{t(`settings.${id}`)}</h3>
      {children}
    </section>
  );
}

/** Elements that search shows or hides together, such as a checkbox and its hint. */
export function Setting({ children }: { children: ReactNode }) {
  return <div className="setting">{children}</div>;
}

/**
 * Hides the settings (a section's children, see `Setting`) that don't match every word of
 * `query`, each word found in the setting's text (label, hint, choices) or its section's
 * title, and the sections left without any. Returns the sections still shown. It reads the
 * rendered text, so that it covers every setting in any language without a list to keep in
 * sync; in another language than English, the English of that text matches too (see
 * `englishLookup`).
 */
export function filterSettings(content: HTMLElement, query: string, i18n: I18n): SectionId[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  const local =
    words.length > 0 && i18n.language !== "en" ? (i18n.getResourceBundle(i18n.language, "translation") as Catalog | undefined) : undefined;
  const english = local ? englishLookup(local, i18n.getResourceBundle("en", "translation") as Catalog) : undefined;
  const shown: SectionId[] = [];
  for (const section of Array.from(content.querySelectorAll<HTMLElement>("section[data-section]"))) {
    const heading = section.querySelector("h3");
    const title = heading ? searchText(heading, english) : "";
    let any = false;
    for (const item of Array.from(section.children)) {
      if (item === heading || !(item instanceof HTMLElement)) continue;
      const text = searchText(item, english);
      item.hidden = !words.every((word) => title.includes(word) || text.includes(word));
      any ||= !item.hidden;
    }
    section.hidden = !any;
    if (any) shown.push(section.dataset.section as SectionId);
  }
  return shown;
}

/**
 * An element's text in lower case, then the English of each of its texts on lines of their
 * own: the words of a query have no spaces, so none matches across the two.
 */
function searchText(element: Element, english: EnglishLookup | undefined) {
  let text = element.textContent ?? "";
  if (english) {
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
    for (let node = walker.nextNode(); node; node = walker.nextNode())
      for (const found of english(node.nodeValue ?? "")) text += `\n${found}`;
  }
  return text.toLowerCase();
}

/**
 * A number field that only reports values that are integers within range. Typed values take
 * effect when the field loses the focus, on Enter or when the dialog closes, not on each
 * key: on the way to 20000, scrollback would be cut to 2 lines (dropping every terminal's
 * history) and the font set to size 1. Stepping takes effect at once.
 */
export function NumberField({
  value,
  min,
  max,
  step,
  onChange,
  "aria-describedby": describedBy,
}: {
  value: number;
  min: number;
  max: number;
  step?: number;
  onChange(n: number): void;
  "aria-describedby"?: string;
}) {
  const [text, setText] = useFieldText(String(value));
  const valid = (n: number) => Number.isInteger(n) && n >= min && n <= max;
  const commit = (next: string) => {
    const n = wholeNumber(next);
    if (next.trim() !== "" && valid(n) && n !== value) {
      onChange(n);
      setText(String(n));
    } else setText(String(value));
  };
  const commitRef = useLatest(() => commit(text));
  useEffect(() => () => commitRef.current(), []);
  return (
    <SpinInput
      value={text}
      min={min}
      max={max}
      step={step}
      start={value}
      aria-invalid={!valid(Number(text))}
      aria-describedby={describedBy}
      onChange={(next, stepped) => {
        setText(next);
        if (stepped) commit(next);
      }}
      onBlur={() => commit(text)}
      onKeyDown={(e) => {
        if (e.key === "Enter" && !isComposing(e)) commit(text);
      }}
    />
  );
}

/**
 * A text field applied as it is typed. `onChange` saves after a pause in typing (see
 * `TYPING_SAVE_DELAY`), not on each key; the field saves what is waiting when it loses the
 * focus or the dialog closes. The stored value comes back trimmed, which must not replace
 * what is being typed: a space typed before the next word would disappear; nor does a value
 * from another window replace a keystroke not saved yet.
 */
export function LiveTextField({
  value,
  onChange,
  ...rest
}: { value: string; onChange(text: string): void } & Omit<InputHTMLAttributes<HTMLInputElement>, "value" | "onChange">) {
  const { flush } = useSettings();
  const [text, setText] = useFieldText(value, (text, value) => text.trim() === value);
  useEffect(() => flush, [flush]);
  return (
    <input
      {...rest}
      value={text}
      onChange={(e) => {
        setText(e.target.value);
        onChange(e.target.value);
      }}
      onBlur={(e) => {
        flush();
        rest.onBlur?.(e);
      }}
    />
  );
}

/**
 * A folder setting: the folder in effect (read only), and buttons to choose another (if
 * `onChoose`), show it in the file manager, and go back to the default (if `reset`).
 */
export function FolderField({
  label,
  path,
  onChoose,
  onShow,
  reset,
}: {
  label: string;
  path: string;
  onChoose?(): void;
  /** Defaults to revealing `path`. */
  onShow?(): void;
  reset?: { label: string; onReset(): void } | null;
}) {
  const { t } = useTranslation();
  return (
    <>
      <Field group title={label}>
        <div className="row">
          <input className="grow" value={path} readOnly title={path} aria-label={label} />
          {onChoose && (
            <button type="button" onClick={onChoose}>
              {t("settings.logChoose")}
            </button>
          )}
          <button type="button" onClick={onShow ?? (() => void revealItemInDir(path).catch(console.error))} disabled={!path}>
            {t("settings.logShow")}
          </button>
        </div>
      </Field>
      {reset && (
        <button type="button" className="link" onClick={reset.onReset}>
          {reset.label}
        </button>
      )}
    </>
  );
}
