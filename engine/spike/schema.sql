DROP TABLE IF EXISTS posts;
DROP TABLE IF EXISTS users;
CREATE TABLE users (id BIGSERIAL PRIMARY KEY, name TEXT NOT NULL, email TEXT NOT NULL);
CREATE TABLE posts (
  id BIGSERIAL PRIMARY KEY,
  title TEXT NOT NULL,
  published BOOLEAN NOT NULL,
  author_id BIGINT NOT NULL REFERENCES users(id)
);
CREATE INDEX posts_author_id ON posts(author_id);
-- 100 users, 20 posts each (2,000 posts), every third post unpublished
INSERT INTO users (name, email)
  SELECT 'user ' || i, 'user' || i || '@example.org' FROM generate_series(1, 100) i;
INSERT INTO posts (title, published, author_id)
  SELECT 'post ' || i, i % 3 <> 0, ((i - 1) / 20) + 1 FROM generate_series(1, 2000) i;
