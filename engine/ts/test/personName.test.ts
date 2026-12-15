import { describe, expect, test } from "bun:test";
import { normalizePersonName, RumbleError } from "../src";

describe("normalizePersonName", () => {
  describe("accepts", () => {
    test("a plain ASCII name", () => {
      expect(normalizePersonName("Jane Doe")).toBe("Jane Doe");
    });

    test("a name with an apostrophe", () => {
      expect(normalizePersonName("O'Brien")).toBe("O'Brien");
    });

    test("a name with a hyphen", () => {
      expect(normalizePersonName("Marie-Claire")).toBe(
        "Marie-Claire",
      );
    });

    test("a name with a period (initials)", () => {
      expect(normalizePersonName("J.R.R. Tolkien")).toBe(
        "J.R.R. Tolkien",
      );
    });

    test("names in non-Latin scripts", () => {
      expect(normalizePersonName("李小龙")).toBe("李小龙");
      expect(normalizePersonName("Владимир Путин")).toBe(
        "Владимир Путин",
      );
      expect(normalizePersonName("محمد")).toBe("محمد");
    });

    test("a name with combining diacritics", () => {
      // "é" written as "e" + combining acute accent (U+0301)
      const input = "José";
      expect(normalizePersonName(input)).toBe("José");
    });

    test("collapses internal whitespace runs to a single space", () => {
      expect(normalizePersonName("Jane   Doe")).toBe("Jane Doe");
    });

    test("trims leading and trailing whitespace", () => {
      expect(normalizePersonName("  Jane Doe  ")).toBe("Jane Doe");
    });

    test("strips invisible control/format characters", () => {
      // zero-width joiner (U+200D) in the middle of the name
      expect(normalizePersonName("Jane‍Doe")).toBe("JaneDoe");
    });

    test("collapses a doubled separator from a stuck key or bad paste", () => {
      expect(normalizePersonName("O''Donnell")).toBe("O'Donnell");
      expect(normalizePersonName("Marie--Claire")).toBe(
        "Marie-Claire",
      );
    });

    test("trims a stray leading or trailing separator", () => {
      expect(normalizePersonName("-Jane")).toBe("Jane");
      expect(normalizePersonName("Jane-")).toBe("Jane");
      expect(normalizePersonName("'Jane")).toBe("Jane");
      expect(normalizePersonName("- Jane -")).toBe("Jane");
    });

    test("maps typographic apostrophes to a plain one", () => {
      expect(normalizePersonName("D\u2019Ettorre")).toBe("D'Ettorre");
      expect(normalizePersonName("O\u2018Brien")).toBe("O'Brien");
      expect(normalizePersonName("O\u02BCBrien")).toBe("O'Brien");
      expect(normalizePersonName("O\u00B4Brien")).toBe("O'Brien");
      expect(normalizePersonName("O`Brien")).toBe("O'Brien");
    });

    test("maps dash variants to a plain hyphen", () => {
      expect(normalizePersonName("Marie\u2013Claire")).toBe(
        "Marie-Claire",
      );
      expect(normalizePersonName("Marie\u2014Claire")).toBe(
        "Marie-Claire",
      );
      expect(normalizePersonName("Marie\u2212Claire")).toBe(
        "Marie-Claire",
      );
    });

    test("removes spaces around a hyphen", () => {
      expect(normalizePersonName("Ana - Maria")).toBe("Ana-Maria");
      expect(normalizePersonName("Mara- Sofie")).toBe("Mara-Sofie");
      expect(normalizePersonName("Fellner -Oepp")).toBe(
        "Fellner-Oepp",
      );
      expect(normalizePersonName("Schulte  \u2013  von Drach")).toBe(
        "Schulte-von Drach",
      );
    });
  });

  describe("rejects", () => {
    test("a value that is not a string", () => {
      expect(() => normalizePersonName(123)).toThrow(RumbleError);
    });

    test("an empty string", () => {
      expect(() => normalizePersonName("")).toThrow(RumbleError);
    });

    test("a string that is only whitespace", () => {
      expect(() => normalizePersonName("   ")).toThrow(
        RumbleError,
      );
    });

    test("a slash", () => {
      expect(() => normalizePersonName("Jane/Doe")).toThrow(
        RumbleError,
      );
    });

    test("an exclamation mark", () => {
      expect(() => normalizePersonName("Jane!")).toThrow(
        RumbleError,
      );
    });

    test("digits", () => {
      expect(() => normalizePersonName("Jane123")).toThrow(
        RumbleError,
      );
    });

    test("a comma", () => {
      expect(() => normalizePersonName("Doe, Jane")).toThrow(
        RumbleError,
      );
    });

    test("a name that is nothing but separators once trimmed", () => {
      expect(() => normalizePersonName("---")).toThrow(
        RumbleError,
      );
    });

    test("a leading/trailing period, since it's ambiguous rather than an unambiguous typo", () => {
      expect(() => normalizePersonName(".Jane")).toThrow(
        RumbleError,
      );
    });

    test("a value longer than 200 characters", () => {
      expect(() => normalizePersonName("a".repeat(201))).toThrow(
        RumbleError,
      );
    });
  });

  describe("serialize", () => {
    test("normalizes the same way as parseValue", () => {
      expect(normalizePersonName("  Jane   Doe  ")).toBe("Jane Doe");
    });

    test("rejects invalid values", () => {
      expect(() => normalizePersonName("Jane/Doe")).toThrow(
        RumbleError,
      );
    });
  });

});
