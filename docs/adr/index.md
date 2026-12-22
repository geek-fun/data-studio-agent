# Architecture decision records (ADRs)

This directory holds Architecture Decision Records (ADRs) for `data-studio-agent` and the desktop suite (AnyTerm, DocKit, and SQLKit).

## ADR format

Each ADR uses the same sections:

- Header and metadata: `# ADR-NNN: <Title>`, `Status`, `Date`, `Authors`, `Deciders`
- Context: current limitations, verified baseline gaps, and existing foundations
- Decision drivers: ranked forces behind the design
- Decision: architecture, contracts, schemas, and invariants
- Architecture decisions (`D1`..`Dn`): citable individual choices with rationale and rejected options
- Implementation plan: phased rollout with behavior-change notes and verification gates
- Consequences: positive, negative, and risk assessments
- Deferred decisions: explicit triggers and expected paths for deferred work
- References: related docs, PRs, and tracking issues

## ADR index

| # | Title | Status | Date |
|---|-------|--------|------|
| [001](./001-enterprise-agent-configuration-runtime-and-governance.md) | Enterprise AI configuration, agent runtime, and unified governance | Accepted | 2026-12-16 |

## Related documentation

- [Architecture](../architecture.md)
- [SSH routing, port forwarding, and credential storage architecture](../tunnel-architecture.md)
- [Integration guide](../integration.md)
- [DBA capability gap analysis](../capability-gaps.md)

## Creating new ADRs

1. Name the file with the next 3-digit sequential number: `002-<slug>.md`, `003-<slug>.md`, etc.
2. Follow the section layout above and keep individual choices citable (`D1`, `D2`, ...).
3. Add a row to the ADR index table above.
