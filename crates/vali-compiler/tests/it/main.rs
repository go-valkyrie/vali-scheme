//! vali-compiler's integration tests, one module per area. They build as
//! one binary so the compiler and its dependencies are linked once, not
//! once per file. Select an area with its module: `--test it libraries::`.

mod artifacts;
mod async_bridges;
mod async_eval;
mod bridges;
mod cache;
mod callback_chain;
mod calls;
mod compile;
mod costs;
mod futures;
mod hostile;
mod lazy;
mod libraries;
mod limits;
mod lower;
mod pausing;
mod repl;
mod scaling;
