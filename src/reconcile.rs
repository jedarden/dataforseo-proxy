//! Compare the ledger with provider history and balance (plan §6.1, §6.2).
//!
//! Phase 0 makes no paid calls and writes no ledger rows, so there is
//! nothing to reconcile yet. This file holds the module slot from plan §6.1;
//! reconciliation arrives with the Phase 1 infrastructure beads.
