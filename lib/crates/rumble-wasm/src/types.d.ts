export interface Catalog {
  models: CatalogModel[];
}

export interface CatalogModel {
  /**
   * Name used to address the model from the host, e.g. `post`.
   */
  name: string;
  /**
   * Database table, e.g. `posts`.
   */
  table: string;
  /**
   * Postgres schema of the table; the connection's `search_path` without.
   */
  schema?: string | undefined;
  fields: CatalogField[];
  /**
   * Relations to other models, for hosts that only know which columns they
   * join: the engine turns them into `belongsTo`, `hasMany` and
   * `hasOne` fields.
   */
  relations?: CatalogRelation[];
}

export interface CatalogField {
  name: string;
  /**
   * Column name, when it differs from `name`.
   */
  column?: string | undefined;
  /**
   * Column type, as Postgres names it (`integer`, `timestamp with time
   * zone`) or short: `bool`, `i16`, `i32`, `i64`, `f32`, `f64`, `string`,
   * `uuid`, `json`, `jsonb`, `timestamp`, `timestamptz`, `date`,
   * `numeric`, or any other Postgres type name (read and written as
   * text). A `[]` suffix makes it an array.
   */
  type?: string | undefined;
  /**
   * A database enum; `type` names the enum type in the database.
   */
  enum?: CatalogEnum | undefined;
  /**
   * The scalar the API shows for the column; the one of its type without.
   */
  scalar?: string | undefined;
  nullable?: boolean;
  primaryKey?: boolean;
  auto?: boolean;
  belongsTo?: CatalogBelongsTo | undefined;
  hasMany?: CatalogHasMany | undefined;
  hasOne?: CatalogHasMany | undefined;
}

export interface CatalogEnum {
  /**
   * The GraphQL type name; derived from the name in the database without
   * (`order_status` becomes `OrderStatusEnum`).
   */
  name?: string;
  values: string[];
}

export interface CatalogBelongsTo {
  target: string;
  /**
   * Fields on this model holding the foreign key.
   */
  key: string[];
  /**
   * Fields on the target model the key references, one for each of `key`.
   */
  references: string[];
}

export interface CatalogHasMany {
  target: string;
  /**
   * The `belongsTo` field on the target model that points back here.
   */
  pair: string;
}

/**
 * Rows of `target` whose `to` columns equal the `from` columns of this model.
 */
export interface CatalogRelation {
  name: string;
  target: string;
  /**
   * Whether it is a list.
   */
  many: boolean;

  /** Whether the one row may be missing, or be hidden from the caller. */
  optional: boolean;
  from: string[];
  to: string[];
}

/**
 * A checked address: trimmed, codes upper-cased, the region resolved to its
 * code where known.
 */
export interface NormalizedAddress {
  streetAddress: string | null;
  locality: string | null;
  region: string | null;
  postalCode: string | null;
  countryCode: string;
}

/**
 * Tells clients what kind of error it is. GraphQL sends it as
 * `extensions.code`; REST and MCP answer with the matching HTTP status.
 */
export type ErrorCode =
  "BAD_REQUEST" | "UNAUTHENTICATED" | "FORBIDDEN" | "NOT_FOUND" | "TIMEOUT";
