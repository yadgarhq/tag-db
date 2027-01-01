# Migration notes

Commands for a human to run, and orderings a human must decide. Nothing here is
applied automatically.

## Migration 5: the envelope references and `tag.name` move to `utf8mb4_nopad_bin` (yaadgaar #1492)

**The argocd gate holds this release.** E4 (ADR-1099) admits no `ALTER TABLE
... MODIFY`. Max pins it by hand, with a NEEDS-HUMAN ack. Nothing in this pull
request touches argocd.

**What it does.** Migration 5 (`exact_envelope_and_name`, `src/schema.rs`) is
one `ALTER TABLE tag`. It moves `project_id`, `owner_user_id`, `team_id`,
`created_by`, `updated_by` and `name` to `CHARACTER SET utf8mb4 COLLATE
utf8mb4_nopad_bin` (ADR-1808). Each column keeps its type, nullability and
default. `tag.id`, `tag.canonical_urn` and the `tag_write` claim keys moved in
migration 4. `tag_write` is not touched.

**No release gate.** No row can make migration 5 fail:

- `tag` has no foreign key, so no re-add can find an orphan.
- The new collation holds apart every pair of values the old ones held apart.
  `uq_tag_name` stays unique.
- MariaDB 11.8.9 applies this ALTER without a table copy. The five envelope
  columns change in place (`ALGORITHM=INSTANT` is accepted for them); `name`
  carries `uq_tag_name`, so its change is `NOCOPY`. Neither re-validates
  `ck_tag_name`.

**Informational checks. Expected 0; they do not stop boot.** Run them on the
live store before the pin if you want to know what changes meaning.

```sql
-- Names the CHECK would refuse (only a row written past the CHECK by hand).
SELECT COUNT(*) FROM tag
 WHERE name REGEXP BINARY '[^a-z0-9.:-]' OR CHAR_LENGTH(name) NOT BETWEEN 1 AND 64;

-- Envelope references with a trailing space. After migration 5 such a value
-- matches only its own spelling.
SELECT COUNT(*) FROM tag
 WHERE project_id LIKE BINARY '% ' OR owner_user_id LIKE BINARY '% '
    OR team_id LIKE BINARY '% ' OR created_by LIKE BINARY '% '
    OR updated_by LIKE BINARY '% ';
```

No tag-db query filters on an envelope reference today; `tag` stores them
and returns them in `Meta`. So a non-zero second count changes no answer.

**Cost.** Measured on a 2-CPU, 2 GiB container on the CI image (digest
`2439dcd7…`) with 100,004 `tag` rows: 0.06 s for the whole ALTER. Not
measured on the estate.

**No undo.** `yadgar-store` refuses to boot an older image against a store at
5, and there is no down migration. Going back means restoring a backup taken
before the pin.
