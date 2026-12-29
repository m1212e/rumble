// Filters of counts that stop the engine. A stopped engine answers nothing
// until the process restarts, so each query runs in a process of its own,
// together with a second one.
import { describe, expect, test } from "bun:test";
import { isolated } from "./isolated";

const count = (where: string) =>
  isolated("readCrash", [`{ postsCount(where: ${where}) }`]);

const next = { data: { __typename: "Query" } };

describe("a count of posts", () => {
  test("whose tags are all in a list", async () => {
    expect(await count('{ tags: { arrayContained: ["a"] } }')).toEqual({
      answer: { data: { postsCount: 2 } },
      next,
    });
  });

  test("by the id of an author who only reads their own row", async () => {
    expect(await count('{ author: { id: { eq: "ada" } } }')).toEqual({
      answer: { data: { postsCount: 2 } },
      next,
    });
  });

  test("whose tags are all in an empty list", async () => {
    expect(await count("{ tags: { arrayContained: [] } }")).toEqual({
      answer: { data: { postsCount: 1 } },
      next,
    });
  });
});
