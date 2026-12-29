-- The default is written by hand, for the users that are there already.
CREATE TYPE "contact" AS ENUM ('phone', 'chat');
CREATE TYPE "role" AS ENUM ('author', 'moderator');
ALTER TABLE "rust_example_users" ADD COLUMN "role" "role" NOT NULL DEFAULT 'author';
ALTER TABLE "rust_example_users" ADD COLUMN "contact" "contact";
ALTER TABLE "rust_example_users" ADD COLUMN "address" BOOLEAN;
ALTER TABLE "rust_example_users" ADD COLUMN "contact_nick" TEXT;
ALTER TABLE "rust_example_users" ADD COLUMN "contact_server" TEXT;
ALTER TABLE "rust_example_users" ADD COLUMN "address_city" TEXT;
ALTER TABLE "rust_example_users" ADD COLUMN "contact_inner" TEXT;
ALTER TABLE "rust_example_users" ADD COLUMN "address_street" TEXT;
