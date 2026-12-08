/**
 * The English of interface text shown in another language, found from the catalogs: the key
 * whose text it is, and that key's English. A search over the rendered text (the settings')
 * then also finds what is searched for in English, the language most names of terminal
 * features are known by.
 */

/** A catalog as i18next holds it: nested objects of texts. */
export interface Catalog {
  readonly [key: string]: string | Catalog;
}

/** The English texts of a text in the interface's language: none if it isn't from the catalog. */
export type EnglishLookup = (text: string) => readonly string[];

const PLURAL_SUFFIX = /_(?:zero|one|two|few|many|other)$/;
const PLACEHOLDER = /\{(\w+)\}/g;

function flatten(catalog: Catalog, prefix = "", into = new Map<string, string>()) {
  for (const [key, value] of Object.entries(catalog)) {
    if (typeof value === "string") into.set(prefix + key, value);
    else flatten(value, `${prefix}${key}.`, into);
  }
  return into;
}

const escapeRegExp = (text: string) => text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");

/** Fills a text's placeholders with the values found, and those not found with nothing. */
const fill = (text: string, values: ReadonlyMap<string, string>) => text.replace(PLACEHOLDER, (_, name: string) => values.get(name) ?? "");

interface Template {
  pattern: RegExp;
  /** The placeholder each group of the pattern captures. */
  names: string[];
  english: string[];
}

/**
 * A text with placeholders as a pattern matching it once they are filled; none when it is
 * nothing but placeholders, which would match any text.
 */
function template(text: string, english: string[]): Template | undefined {
  // Literal text at even indices, placeholder names at odd ones.
  const parts = text.split(/\{(\w+)\}/);
  if (!parts.some((part, i) => i % 2 === 0 && part.trim())) return;
  const names: string[] = [];
  let source = "";
  parts.forEach((part, i) => {
    if (i % 2 === 0) source += escapeRegExp(part);
    else {
      // Twice in the text, the same value both times.
      const seen = names.indexOf(part);
      if (seen >= 0) source += `\\${seen + 1}`;
      else {
        names.push(part);
        source += "(.+?)";
      }
    }
  });
  return { pattern: new RegExp(`^${source}$`, "s"), names, english };
}

const lookups = new WeakMap<Catalog, WeakMap<Catalog, EnglishLookup>>();

/**
 * Looks texts of the `local` catalog up in `english`. A text the same in several keys has
 * the English of each, one with placeholders has its English filled with the values found
 * in it, and a plural has the English of each of its forms, since the count that chose its
 * form in one language may choose another in English. Texts are looked up whole (trimmed),
 * as each `t()` renders one text node. Built once for a pair of catalogs.
 */
export function englishLookup(local: Catalog, english: Catalog): EnglishLookup {
  let byEnglish = lookups.get(local);
  if (!byEnglish) lookups.set(local, (byEnglish = new WeakMap()));
  let lookup = byEnglish.get(english);
  if (!lookup) byEnglish.set(english, (lookup = build(local, english)));
  return lookup;
}

function build(local: Catalog, english: Catalog): EnglishLookup {
  const englishTexts = new Map<string, string[]>();
  for (const [key, text] of flatten(english)) {
    const base = key.replace(PLURAL_SUFFIX, "");
    englishTexts.set(base, [...(englishTexts.get(base) ?? []), text]);
  }
  const exact = new Map<string, string[]>();
  const templates: Template[] = [];
  for (const [key, text] of flatten(local)) {
    const texts = englishTexts.get(key.replace(PLURAL_SUFFIX, ""));
    if (!texts) continue;
    const trimmed = text.trim();
    if (!/\{\w+\}/.test(trimmed)) exact.set(trimmed, [...(exact.get(trimmed) ?? []), ...texts]);
    else {
      const found = template(trimmed, texts);
      if (found) templates.push(found);
    }
  }

  const cache = new Map<string, readonly string[]>();
  return (text) => {
    const trimmed = text.trim();
    let result = cache.get(trimmed);
    if (result) return result;
    const found = new Set<string>();
    for (const english of exact.get(trimmed) ?? []) found.add(fill(english, new Map()));
    if (!found.size && trimmed)
      for (const { pattern, names, english } of templates) {
        const match = pattern.exec(trimmed);
        if (!match) continue;
        const values = new Map(names.map((name, i) => [name, match[i + 1]]));
        for (const text of english) found.add(fill(text, values));
      }
    // Untranslated (a name, say): nothing to add.
    found.delete(trimmed);
    result = [...found];
    cache.set(trimmed, result);
    return result;
  };
}
