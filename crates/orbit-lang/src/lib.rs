pub mod ast;
pub mod bytecode;
pub mod checker;
pub mod compiler;
pub mod lexer;
pub mod parser;

pub use bytecode::{Op, PassCode, ProgramImage};
pub use checker::{CheckError, MemoryReport};

pub fn compile_source(src: &str) -> Result<(ProgramImage, MemoryReport), Vec<CheckError>> {
    let tokens = lexer::tokenize(src).map_err(|e| vec![e])?;
    let program = parser::parse(&tokens).map_err(|e| vec![e])?;
    let report = checker::check(&program)?;
    let image = compiler::compile(&program, &report).map_err(|e| vec![e])?;
    Ok((image, report))
}
