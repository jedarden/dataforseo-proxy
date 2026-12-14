//! Reservations, settlement and budgets (plan §6.1, §7).
//!
//! Phase 0 is the walking skeleton and carries no ledger logic (bead
//! dfsp-e96847a1). This file exists so the storage bead owns the module
//! boundary described in plan §6.1: before any paid request the proxy writes
//! a reservation here in one transaction with the budget check, and settles
//! it together with the stored response. The `responses.ledger_id` column
//! created by migration 0001 points at this module's future table.
