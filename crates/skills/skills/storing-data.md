+++
id = "storing-data"
title = "Storing Data"
description = "Database schemas, transactions, owning query components, and safe forward migrations."
delivery = "auto"
tier = "scoped"
roles = ["coding", "implementer", "low_level_engineering", "quick_mechanical", "security", "reviewer"]
actions = ["storing_data"]
touched_path_patterns = ["*.sql", "migrations/", "*store*", "*db*", "schema.*", "prisma/", "drizzle/"]
signal_terms = ["sql", "sqlite", "postgres", "postgresql", "migration", "migrations", "schema", "table", "query", "queries", "store"]
+++

- Store only durable facts and links (primary IDs, foreign keys, parent links). Never persist columns that duplicate values derivable on read (display keys, child indices, cached copies of parent fields).
- Run every query inside the dedicated store component that owns that table or collection in the project's single query layer. Never pass raw database handles out to routes, workers, or adapters.
- Keep column and field names strictly inside the owning store component; callers pass and receive typed domain models converted at the store boundary.
- Execute each logical mutation inside one database transaction; never make network calls inside a transaction.
- Write only caller-supplied fields on partial updates, and use conditional SQL updates (`WHERE` guards / CAS) instead of check-then-act sequences in application code.
- Fix migration defects with a forward migration; never silently mutate settled historical migrations.
- Copy data into new schemas while leaving old data intact during migrations; delete obsolete structures only in a separate later step once safe.
- Inspect existing storage state before changing mount points or paths. Never destroy data without positive verification and explicit confirmation listing what will be removed.
