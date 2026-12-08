import { describe, expect, it } from "vitest";

import { englishLookup, type Catalog } from "./englishText";
import en from "../locales/en.json";
import ja from "../locales/ja.json";

const english: Catalog = {
  settings: { font: "Font", show: "Show", scrollback: "Keep {count} lines", folder: "{path}", pair: "{a} and {a}" },
  view: { show: "View" },
  files: { count_one: "{count} file", count_other: "{count} files" },
  name: "SSH",
};
const local: Catalog = {
  settings: { font: "フォント", show: "表示", scrollback: "{count}行を保持", folder: "{path}", pair: "{a}と{a}" },
  view: { show: "表示" },
  files: { count_other: "{count}個のファイル" },
  name: "SSH",
};

describe("englishLookup", () => {
  const lookup = englishLookup(local, english);

  it("finds the English of a text, trimmed", () => {
    expect(lookup("フォント")).toEqual(["Font"]);
    expect(lookup(" フォント\n")).toEqual(["Font"]);
  });

  it("finds the English of each key with the same text", () => {
    expect(lookup("表示")).toEqual(["Show", "View"]);
  });

  it("fills the English with the values found in the text", () => {
    expect(lookup("5000行を保持")).toEqual(["Keep 5000 lines"]);
    expect(lookup("aとa")).toEqual(["a and a"]);
    expect(lookup("aとb")).toEqual([]);
  });

  it("finds each form of a plural", () => {
    expect(lookup("1個のファイル")).toEqual(["1 file", "1 files"]);
  });

  it("finds nothing for text not from the catalog, or a text that is only placeholders", () => {
    expect(lookup("Solarized Dark")).toEqual([]);
    expect(lookup("C:\\Users")).toEqual([]);
    expect(lookup("")).toEqual([]);
  });

  it("adds nothing for a text the same in English", () => {
    expect(lookup("SSH")).toEqual([]);
  });

  it("is built once for a pair of catalogs", () => {
    expect(englishLookup(local, english)).toBe(lookup);
  });

  it("works on the app's catalogs", () => {
    const app = englishLookup(ja, en);
    expect(app(ja.settings.terminal)).toContain(en.settings.terminal);
  });
});
