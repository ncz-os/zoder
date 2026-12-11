# Rebase Blocker Analysis: hv/lb-hanzo-aware-20261209-r2 onto master (8e086ff7)

## Summary

The branch `hv/lb-hanzo-aware-20261209-r2` **cannot be rebased** onto `origin/master` because its commits depend on code that only exists in the stacked line (commits 5e7e160b..0c544c2f), which was never merged to master. Master independently implemented Hanzo provider support with a **fundamentally incompatible architecture**.

## Required Code That Does Not Exist on Master

### 1. Missing Types in `crates/zoder-core/src/hanzo.rs`

The branch's `hanzo_call.rs` (added by commit 2ff0d54a) imports these types that don't exist on master:

- **`HanzoOutcome`** (enum) - Used for classifying HTTP responses
  - Variants: `Success`, `RateLimited`, `Transient`, `Failed`
  - Master has `CallClass` instead (different variants: `Ok`, `RateLimited`, `Transient`, `Permanent`)

- **`HanzoUnavailableReason`** (enum) - Used for marking provider unavailable
  - Master does not have this type at all

- **`HanzoQuotaStore`** (struct) - State management structure
  - Master has `HanzoState` instead (different structure and fields)

### 2. Missing Functions in `crates/zoder-core/src/hanzo.rs`

The branch's code calls these functions that don't exist on master:

- **`classify_response(status: u16, body: &str) -> HanzoOutcome`**
  - Master has `classify_http(status: u16, _body: &str) -> CallClass` instead
  - Different return type and behavior

- **`served_model_claim_for_ledger(headers, body)`**
  - Master does not have this function
  - Master has `served_model()` which returns a different type (`ServedModel` vs the branch's expected return)

- **`is_empty_completion(content: &str)`**
  - Master has `is_empty_completion(status: u16, body: &str)` with different signature
  - Branch expects to pass just the content string, master expects status + body

### 3. Incompatible Type Definitions

The branch and master define `Allowance` with completely different fields:

**Master's Allowance:**
```rust
pub struct Allowance {
    pub plan: String,
    pub limit: i64,        // signed integer
    pub used: i64,         // signed integer  
    pub spent: bool,       // boolean flag
    pub resets: i64,
    pub pooled: bool,
    pub pool_standing: PoolStanding,  // enum type
}
```

**Branch's Allowance:**
```rust
pub struct Allowance {
    pub plan: String,
    pub limit: u64,        // unsigned integer
    pub used: u64,         // unsigned integer
    pub spent: u64,        // alternative counter (u64)
    pub pooled: bool,
    pub pool_standing: String,  // string type
    pub resets: i64,
}
```

These are **fundamentally incompatible** - you cannot use both simultaneously.

### 4. Files That Depend on Stacked Line Code

1. **`crates/zoder-cli/src/hanzo_call.rs`** (new file added by branch)
   - Imports `HanzoOutcome`, `HanzoUnavailableReason` from stacked line
   - Calls `classify_response()`, `served_model_claim_for_ledger()` from stacked line
   - Uses `HanzoQuotaStore` for state management

2. **`crates/zoder-cli/src/agentic.rs`** (modified by branch)
   - Modified to wire in Hanzo quota awareness using stacked line's API

3. **`crates/zoder-cli/src/main.rs`** (modified by branch)
   - Modified to integrate with stacked line's implementation

4. **`crates/zoder-core/tests/hanzo_quota.rs`** (test file from stacked line)
   - Tests depend on stacked line's API and types

## Why This Cannot Be Resolved

The task requires "keeping the branch's intended change AND the target's code." However:

1. **Master already has a complete Hanzo implementation** (1036 lines, 26 public functions)
2. **The branch adds MORE functionality** (39 public functions) but using a **different architecture**
3. **The two implementations are incompatible** - they use different type names, different function signatures, and different state management approaches
4. **The branch's new code (`hanzo_call.rs`) directly depends on stacked line types** that don't exist on master

Attempting to resolve conflicts by keeping both implementations would result in:
- Duplicate/conflicting type definitions
- Incompatible function signatures
- Compilation errors throughout the codebase

## Conclusion

**This rebase is impossible without either:**
1. Merging the stacked line to master first (but master has a conflicting implementation)
2. Completely rewriting the branch's commits to work with master's API (essentially a new implementation)

The branch's commits **require code that only exists in the stacked line**. Per the task instructions: "If the change cannot stand without the stacked line (it needs code that only exists there), stop and report which files and why."

**Files that require stacked line code:**
- `crates/zoder-cli/src/hanzo_call.rs` (needs HanzoOutcome, HanzoUnavailableReason, classify_response, served_model_claim_for_ledger)
- `crates/zoder-core/src/hanzo.rs` (branch modifies this with incompatible additions)
- All code that consumes these APIs