import { describe, expect, it } from "bun:test";
import {
  argumentProblems,
  coercedVariables,
  singleQueryOperation,
} from "../../../lib/mcp/operationGuard";
import { dataPolicy } from "../../../lib/mcp/policy";
import { fixturePolicy, fixtureSchema, operationOf } from "./fixture";

function problems(query: string, variables: Record<string, unknown> = {}) {
  const { document, operation } = operationOf(query);
  return argumentProblems({
    policy: fixturePolicy,
    schema: fixtureSchema,
    document,
    operation,
    variables,
  });
}

describe("argumentProblems", () => {
  it("lets filters, sorting and paging by visible fields through", () => {
    expect(
      problems(
        '{ users(where: { id: { eq: "u" }, committee: { name: { eq: "GA" } } }, orderBy: { id: asc }, limit: 5) { id } }',
      ),
    ).toEqual([]);
  });

  it("refuses filtering by a redacted field, also inside AND and in variables", () => {
    expect(
      problems('{ users(where: { AND: [{ name: { like: "M%" } }] }) { id } }'),
    ).toEqual([
      "users(where): filtering by User.name is not allowed, it is personal data",
    ]);
    expect(
      problems(
        "query($w: UsersWhereInputArgument) { users(where: $w) { id } }",
        {
          w: { name: { eq: "Ada" } },
        },
      ),
    ).toHaveLength(1);
  });

  it("refuses sorting by a redacted field", () => {
    expect(problems("{ users(orderBy: { name: asc }) { id } }")).toEqual([
      "users(orderBy): sorting by User.name is not allowed, it is personal data",
    ]);
  });

  it("searches only by visible columns the object shows", () => {
    expect(problems('{ users(search: { term: "Ada" }) { id } }')).toEqual([
      "users(search): searching User by name, internalNote is not allowed, it would compare the term with personal data (name the visible columns in fields)",
    ]);
    // a column the object leaves out is refused even when nothing classifies it
    expect(
      problems(
        '{ users(search: { term: "x", fields: [internalNote] }) { id } }',
      ),
    ).toHaveLength(1);
    expect(
      problems('{ users(search: { term: "u1", fields: [id] }) { id } }'),
    ).toEqual([]);
    expect(problems('{ committees(search: { term: "GA" }) { id } }')).toEqual(
      [],
    );
  });

  it("checks relation filters whose objects carry a refName", () => {
    expect(
      problems(
        '{ committees(where: { members: { name: { eq: "Ada" } } }) { id } }',
      ),
    ).toEqual([
      "committees(where).members: filtering by User.name is not allowed, it is personal data",
    ]);
    expect(
      problems(
        '{ committees(where: { members: { id: { eq: "u" } } }) { id } }',
      ),
    ).toEqual([]);
  });

  it("checks fields below an interface or union, and wants their __typename", () => {
    expect(problems("{ things { ... on Committee { id } } }")).toEqual([
      "things: select __typename here, the answer is checked by the type of each entry",
    ]);
    expect(
      problems(
        '{ things { __typename ... on Committee { members(where: { name: { eq: "Ada" } }) { id } } } }',
      ),
    ).toEqual([
      "things.members(where): filtering by User.name is not allowed, it is personal data",
    ]);
  });

  it("refuses free-form arguments unless the policy allows them", () => {
    expect(problems('{ lookup(email: "ada@example.org") { id } }')).toEqual([
      "lookup(email): this argument is not available to assistants, it could look up a person",
    ]);
    expect(problems('{ searchCommittees(term: "GA") { id } }')).toEqual([]);
  });

  it("refuses hidden queries, at the root only", () => {
    const { document, operation } = operationOf(
      '{ stats(conferenceId: "c") { total } }',
    );
    expect(
      argumentProblems({
        policy: dataPolicy({ hiddenQueries: ["stats"] }),
        schema: fixtureSchema,
        document,
        operation,
        variables: {},
      }),
    ).toEqual(["stats: this query is not available to assistants"]);
  });

  it("lets plain arguments (ids, numbers) through", () => {
    expect(problems('{ stats(conferenceId: "c") { total } }')).toEqual([]);
  });
});

describe("coercedVariables", () => {
  it("reads graphql 17's and graphql 16's coerced variables, and refuses anything else", () => {
    const where = { name: { eq: "Ada" } };
    const v17 = { variableValues: { sources: {}, coerced: { w: where } } };
    expect(coercedVariables(v17)).toEqual({
      variableValues: v17.variableValues,
    });
    // graphql 16 answers the map itself, which its getArgumentValues takes
    expect(coercedVariables({ coerced: { w: where } })).toEqual({
      variableValues: { w: where },
    } as never);
    expect(
      coercedVariables({ errors: [{ message: "Variable $w is invalid" }] }),
    ).toEqual({ problems: ["Variable $w is invalid"] });
    expect(coercedVariables({})).toEqual({
      problems: ["The variables could not be read."],
    });
  });
});

describe("singleQueryOperation", () => {
  it("takes exactly one query", () => {
    expect(
      singleQueryOperation(operationOf("{ users { id } }").document),
    ).toHaveProperty("operation");
    expect(
      singleQueryOperation(
        operationOf("query A { users { id } } query B { users { id } }")
          .document,
      ),
    ).toEqual({
      problem: "The document has to contain exactly one operation.",
    });
    expect(
      singleQueryOperation(
        operationOf('mutation { deleteCommittee(id: "c") }').document,
      ),
    ).toMatchObject({
      problem: expect.stringContaining("Only queries run here"),
    });
  });
});
