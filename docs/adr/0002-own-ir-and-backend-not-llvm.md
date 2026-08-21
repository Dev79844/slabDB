---
status: accepted
---

# Our own IR and machine-code backend, not LLVM

The obvious way to compile queries to machine code is to emit LLVM IR, and it
is what HyPer did. We are not doing that, because Umbra's central lesson on the
compilation side is that LLVM's *compile latency* was HyPer's weakness: Umbra
introduced its own IR and a direct machine-code backend to get a "flying start"
on short queries, keeping LLVM only as an optional optimizing tier for
long-running ones (Kersten, Leis & Neumann, *"Tidy Tuples and Flying Start"*).
Delegating the backend to LLVM would skip the part of Umbra this project is
here to learn.

## Consequences

- M9 is a real compiler: our own IR, our own register allocation, our own
  instruction encoding.
- The choice of a *third-party optimizing tier* — LLVM, Cranelift, or none — is
  deliberately left open. It is a decision to make once the direct backend
  exists and a crossover point has been measured, not before.
- This is independent of the dependency policy (ADR-0003). Third-party crates
  being permitted does not readmit LLVM as the primary path; the reason for
  writing the backend is architectural, not about dependency count.
