//! Rewrites the pinned unkernel SMP kernel so the host sees `kw_run`.
//!
//! `kw_run` is inlined into `user_mode_loop`, so it cannot be replaced. The inlined region is
//! closed (no branch leaves it) and only reads two locals set before it: the `kw_cpu` and the
//! `kw_regs` pointers. It is wrapped in a loop:
//!
//! ```text
//! loop
//!   direct_run(cpu, regs)      ;; run translated code as far as it goes
//!   <inlined kw_run>           ;; the kernel's emulator takes the instruction left over
//!   br_if 0 (direct_after(cpu, event))
//! end
//! ```
//!
//! The positions below belong to one kernel build and are checked before use.

use std::convert::Infallible;
use wasm_encoder::reencode::{Error, Reencode, utils};
use wasm_encoder::{
    BlockType, CodeSection, EntityType, ImportSection, Instruction, Module, TypeSection, ValType,
};
use wasmparser::{FunctionBody, ImportSectionReader, Parser, TypeSectionReader};
use wasmtime::{Result, format_err};

const IMPORTS: u32 = 89;
const ADDED: u32 = 4;
const USER_LOOP: u32 = 245;
/// First and last instruction of the inlined `kw_run`.
const REGION: (usize, usize) = (307, 20770);
const LOCAL_CPU: u32 = 3;
const LOCAL_REGS: u32 = 0;
const LOCAL_EVENT: u32 = 60;
const FLUSH_RANGE: u32 = 17066;
// kw_flush_tlb_all is folded into Cpu.flushAll, also called by kw_set_pgd.
const FLUSH_ALL: u32 = 15943;
/// Address of the emulator's code epoch, bumped by every guest `IC IVAU`.
pub const CODE_EPOCH: usize = 12_092_032;

const RUN: u32 = 0;
const AFTER: u32 = 1;
const FLUSH: u32 = 2;
const KICK: u32 = 3;

#[derive(Default)]
struct Hooks {
    types: u32,
    next: u32,
    wrapped: bool,
    problem: Option<&'static str>,
}

impl Reencode for Hooks {
    type Error = Infallible;

    fn parse_type_section(
        &mut self,
        types: &mut TypeSection,
        section: TypeSectionReader<'_>,
    ) -> Result<(), Error<Infallible>> {
        for group in section {
            let group = group?;
            self.types += group.types().len() as u32;
            self.parse_recursive_type_group(types.ty(), group)?;
        }
        types.ty().function([ValType::I64, ValType::I64], []);
        types
            .ty()
            .function([ValType::I64, ValType::I32], [ValType::I32]);
        types.ty().function([ValType::I64, ValType::I64], []);
        types.ty().function([], []);
        Ok(())
    }

    fn parse_import_section(
        &mut self,
        imports: &mut ImportSection,
        section: ImportSectionReader<'_>,
    ) -> Result<(), Error<Infallible>> {
        for (i, name) in ["direct_run", "direct_after", "direct_flush", "direct_kick"]
            .iter()
            .enumerate()
        {
            imports.import(
                "unkernel_rs",
                name,
                EntityType::Function(self.types + i as u32),
            );
        }
        utils::parse_import_section(self, imports, section)
    }

    fn function_index(&mut self, index: u32) -> Result<u32, Error<Infallible>> {
        Ok(index.saturating_add(ADDED))
    }

    fn parse_function_body(
        &mut self,
        code: &mut CodeSection,
        body: FunctionBody<'_>,
    ) -> Result<(), Error<Infallible>> {
        let index = IMPORTS + self.next;
        self.next += 1;
        let mut func = self.new_function_with_parsed_locals(&body)?;
        let mut ops = body.get_operators_reader()?;
        match index {
            // The range functions pass (start, end), the others an empty range: everything.
            FLUSH_RANGE => {
                func.instruction(&Instruction::LocalGet(1));
                func.instruction(&Instruction::LocalGet(2));
                func.instruction(&Instruction::Call(FLUSH));
            }
            FLUSH_ALL => {
                func.instruction(&Instruction::I64Const(0));
                func.instruction(&Instruction::I64Const(-1));
                func.instruction(&Instruction::Call(FLUSH));
            }
            _ => {}
        }
        let mut n = 0usize;
        let mut depth = 0u32;
        while !ops.eof() {
            let op = self.parse_instruction(&mut ops)?;
            if index == USER_LOOP {
                if n == REGION.0 - 1 && !matches!(op, Instruction::GlobalSet(2)) {
                    self.problem = Some("kw_run does not start where expected");
                }
                if n == REGION.0 {
                    func.instruction(&Instruction::Loop(BlockType::Empty));
                    func.instruction(&Instruction::LocalGet(LOCAL_CPU));
                    func.instruction(&Instruction::LocalGet(LOCAL_REGS));
                    func.instruction(&Instruction::Call(RUN));
                }
                if (REGION.0..=REGION.1).contains(&n) {
                    let mut leaves = |d: u32| {
                        if d >= depth {
                            self.problem = Some("a branch leaves kw_run");
                        }
                    };
                    match &op {
                        Instruction::Br(d) | Instruction::BrIf(d) => leaves(*d),
                        Instruction::BrTable(t, d) => {
                            t.iter().for_each(|d| leaves(*d));
                            leaves(*d);
                        }
                        Instruction::Return => leaves(u32::MAX),
                        Instruction::LocalSet(l) | Instruction::LocalTee(l)
                            if *l == LOCAL_CPU || *l == LOCAL_REGS =>
                        {
                            leaves(u32::MAX)
                        }
                        Instruction::Block(_) | Instruction::Loop(_) | Instruction::If(_) => {
                            depth += 1
                        }
                        Instruction::End => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                }
            }
            func.instruction(&op);
            if matches!(op, Instruction::MemoryAtomicNotify(_)) {
                // Another CPU may have got an interrupt; on a hypervisor it does not poll.
                func.instruction(&Instruction::Call(KICK));
            }
            if index == USER_LOOP && n == REGION.1 {
                if depth != 0 || !matches!(op, Instruction::LocalSet(LOCAL_EVENT)) {
                    self.problem = Some("kw_run does not end where expected");
                }
                func.instruction(&Instruction::LocalGet(LOCAL_CPU));
                func.instruction(&Instruction::LocalGet(LOCAL_EVENT));
                func.instruction(&Instruction::Call(AFTER));
                func.instruction(&Instruction::BrIf(0));
                func.instruction(&Instruction::End);
                self.wrapped = true;
            }
            n += 1;
        }
        code.function(&func);
        Ok(())
    }
}

/// Adds the hooks to the raw kernel module, before any other rewrite renumbers it.
pub fn hook_kernel(wasm: &[u8]) -> Result<Vec<u8>> {
    let mut module = Module::new();
    let mut hooks = Hooks::default();
    hooks.parse_core_module(&mut module, Parser::new(0), wasm)?;
    if let Some(problem) = hooks.problem {
        return Err(format_err!("direct JIT: {problem}"));
    }
    if !hooks.wrapped {
        return Err(format_err!("direct JIT: this kernel has no known kw_run"));
    }
    Ok(module.finish())
}
