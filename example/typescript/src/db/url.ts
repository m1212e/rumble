/** The database of `bun run dev:docker`, unless `DATABASE_URL` names yours. */
export const databaseUrl =
  process.env.DATABASE_URL ??
  "postgres://postgres:postgres@localhost:5432/postgres";
