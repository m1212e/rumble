import { describe, expect, test } from "bun:test";
import { normalizeEmailAddress, RumbleError } from "../src";

describe("normalizeEmailAddress", () => {
  describe("accepts", () => {
    test("a plain email address", () => {
      expect(normalizeEmailAddress("jane@example.com")).toBe(
        "jane@example.com",
      );
    });

    test("lowercases a mixed-case address", () => {
      expect(normalizeEmailAddress("Jane.Doe@Example.COM")).toBe(
        "jane.doe@example.com",
      );
    });

    test("an address with a subdomain", () => {
      expect(normalizeEmailAddress("jane@mail.example.com")).toBe(
        "jane@mail.example.com",
      );
    });
  });

  describe("rejects", () => {
    test("a value that is not a string", () => {
      expect(() => normalizeEmailAddress(123)).toThrow(
        RumbleError,
      );
    });

    test("a value missing an @", () => {
      expect(() => normalizeEmailAddress("jane.example.com")).toThrow(
        RumbleError,
      );
    });

    test("a value missing a domain", () => {
      expect(() => normalizeEmailAddress("jane@")).toThrow(
        RumbleError,
      );
    });
  });

  describe("serialize", () => {
    test("lowercases the same way as parseValue", () => {
      expect(normalizeEmailAddress("Jane@Example.com")).toBe(
        "jane@example.com",
      );
    });

    test("rejects invalid values", () => {
      expect(() => normalizeEmailAddress("not-an-email")).toThrow(
        RumbleError,
      );
    });
  });

});
