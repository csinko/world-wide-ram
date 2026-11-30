//! The ORBIT (`.orb`) language compiler.
//!
//! Compiles orbital pass programs into compact stack-machine bytecode (`.orbc`)
//! small enough to ride inside a single UDP stripe. At compile time the checker
//! enforces two invariants:
//!
//! 1. **Physical memory bounds**: `@reg` (16 B), `@regional` (48 KB), `@ocean` (2 MB).
//! 2. **Statelessness**: top-level local variables are rejected (`E009`) because
//!    any state stored outside the orbital tiers would be lost on `kill -9`.

pub mod ast;
pub mod bytecode;
pub mod checker;
pub mod compiler;
pub mod lexer;
pub mod parser;

pub use bytecode::{Op, ProgramImage};
pub use checker::{CheckError, MemoryReport};

/// Lex, parse, physics-check, and compile `.orb` source into a single-packet `.orbc` image.
pub fn compile_source(src: &str) -> Result<(ProgramImage, MemoryReport), Vec<CheckError>> {
    let tokens = lexer::tokenize(src).map_err(|e| vec![e])?;
    let program = parser::parse(&tokens).map_err(|e| vec![e])?;
    let report = checker::check(&program)?;
    let image = compiler::compile(&program, &report).map_err(|e| vec![e])?;
    Ok((image, report))
}
