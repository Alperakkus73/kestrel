//! AST -> Bytecode Compiler with lexical scopes, upvalue closures, hoisting, destructuring,
//! classes, exception handlers (`try/catch/finally`), optional chaining, and completion values.

use thiserror::Error;

use crate::ast::*;
use crate::bytecode::{ExceptionHandler, FunctionProto, Op, UpvalueDesc};
use crate::heap::Heap;
use crate::interner::StringInterner;
use crate::value::{JsValue, KeyId};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("CompileError: {0}")]
pub struct CompileError(pub String);

#[derive(Debug, Clone)]
struct LocalVar {
    name: KeyId,
    slot: u16,
    depth: u32,
    is_const: bool,
    is_captured: bool,
}

#[derive(Debug, Clone)]
struct LoopContext {
    label: Option<String>,
    continue_target: Option<u32>,
    continue_patches: Vec<u32>,
    break_patches: Vec<u32>,
    scope_depth: u32,
    is_switch: bool,
}

struct FnCompiler {
    proto: FunctionProto,
    locals: Vec<LocalVar>,
    next_slot: u16,
    scope_depth: u32,
    loops: Vec<LoopContext>,
    is_script: bool,
    /// Dedicated hidden local slot holding top-level script completion value.
    completion_slot: Option<u16>,
    /// Stack of active `finally` blocks so `return`/`break`/`continue` run them.
    pending_finally_depth: u32,
}

impl FnCompiler {
    fn new(name: KeyId, is_script: bool, is_arrow: bool, is_async: bool) -> Self {
        let mut proto = FunctionProto::new(name);
        proto.is_arrow = is_arrow;
        proto.is_async = is_async;
        let mut c = Self {
            proto,
            locals: Vec::new(),
            next_slot: 0,
            scope_depth: 0,
            loops: Vec::new(),
            is_script,
            completion_slot: None,
            pending_finally_depth: 0,
        };
        if is_script {
            let slot = c.alloc_temp_slot();
            c.completion_slot = Some(slot);
        }
        c
    }

    fn alloc_temp_slot(&mut self) -> u16 {
        let slot = self.next_slot;
        self.next_slot += 1;
        if self.next_slot > self.proto.local_count {
            self.proto.local_count = self.next_slot;
        }
        slot
    }

    fn declare_local(&mut self, name: KeyId, is_const: bool) -> u16 {
        // Reuse existing local in the same scope depth (e.g., `var` redeclaration).
        for local in self.locals.iter_mut().rev() {
            if local.depth < self.scope_depth {
                break;
            }
            if local.name == name {
                return local.slot;
            }
        }
        let slot = self.alloc_temp_slot();
        self.locals.push(LocalVar {
            name,
            slot,
            depth: self.scope_depth,
            is_const,
            is_captured: false,
        });
        slot
    }

    fn resolve_local(&self, name: KeyId) -> Option<(u16, bool)> {
        for local in self.locals.iter().rev() {
            if local.name == name {
                return Some((local.slot, local.is_const));
            }
        }
        None
    }

    fn mark_captured(&mut self, slot: u16) {
        for local in self.locals.iter_mut().rev() {
            if local.slot == slot {
                local.is_captured = true;
                break;
            }
        }
    }

    fn add_upvalue(&mut self, is_local: bool, index: u16) -> u16 {
        for (i, uv) in self.proto.upvalues.iter().enumerate() {
            if uv.is_local == is_local && uv.index == index {
                return i as u16;
            }
        }
        let idx = self.proto.upvalues.len() as u16;
        self.proto.upvalues.push(UpvalueDesc { is_local, index });
        idx
    }

    fn begin_scope(&mut self) {
        self.scope_depth += 1;
    }

    fn end_scope(&mut self) {
        while let Some(last) = self.locals.last() {
            if last.depth < self.scope_depth {
                break;
            }
            let local = self.locals.pop().unwrap();
            if local.is_captured {
                self.proto.emit(Op::CloseUpvalue(local.slot));
            }
        }
        self.scope_depth -= 1;
    }

    fn emit_jump(&mut self, op: Op) -> u32 {
        self.proto.emit(op)
    }

    fn patch_jump(&mut self, idx: u32) {
        let target = self.proto.ops.len() as u32;
        match &mut self.proto.ops[idx as usize] {
            Op::Jump(t)
            | Op::JumpIfFalse(t)
            | Op::JumpIfTrue(t)
            | Op::JumpIfNullish(t)
            | Op::JumpIfNotUndefined(t) => *t = target,
            _ => unreachable!("patch_jump called on non-jump op"),
        }
    }

    fn patch_jump_to(&mut self, idx: u32, target: u32) {
        match &mut self.proto.ops[idx as usize] {
            Op::Jump(t)
            | Op::JumpIfFalse(t)
            | Op::JumpIfTrue(t)
            | Op::JumpIfNullish(t)
            | Op::JumpIfNotUndefined(t) => *t = target,
            _ => unreachable!("patch_jump_to called on non-jump op"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum VarRef {
    Local(u16),
    Upvalue(u16),
    Global(KeyId),
}

pub struct Compiler<'a> {
    heap: &'a mut Heap,
    interner: &'a mut StringInterner,
    frames: Vec<FnCompiler>,
    /// Map from module dependency specifier string -> hidden module-local `KeyId` holding its namespace object.
    module_dep_slots: ahash::AHashMap<String, KeyId>,
    /// Live import bindings: `local_ident_key -> (dep_slot_hidden_key, imported_export_key)`.
    module_imports: ahash::AHashMap<KeyId, (KeyId, KeyId)>,
}

impl<'a> Compiler<'a> {
    pub fn compile_program(
        program: &Program,
        heap: &'a mut Heap,
        interner: &'a mut StringInterner,
    ) -> Result<u32, CompileError> {
        let main_name = interner.intern("<script>");
        let mut compiler = Self {
            heap,
            interner,
            frames: vec![FnCompiler::new(main_name, true, false, false)],
            module_dep_slots: ahash::AHashMap::new(),
            module_imports: ahash::AHashMap::new(),
        };
        compiler.cur_mut().proto.strict = program.strict;
        if let Some(slot) = compiler.cur().completion_slot {
            compiler.cur_mut().proto.emit(Op::Undefined);
            compiler.cur_mut().proto.emit(Op::SetLocal(slot));
            compiler.cur_mut().proto.emit(Op::Pop);
        }

        // Hoist `function` declarations and `var` names at script level.
        compiler.hoist_statements(&program.body, true)?;

        for stmt in &program.body {
            compiler.compile_stmt(stmt, None)?;
        }

        if let Some(slot) = compiler.cur().completion_slot {
            compiler.cur_mut().proto.emit(Op::GetLocal(slot));
        } else {
            compiler.cur_mut().proto.emit(Op::Undefined);
        }
        compiler.cur_mut().proto.emit(Op::Return);

        let proto = compiler.frames.pop().unwrap().proto;
        Ok(compiler.heap.add_proto(proto))
    }

    /// Compile an ES2024 module with isolated lexical scope, live export getters, and live import bindings.
    ///
    /// Expects 2 runtime arguments: `(exports_namespace_obj, deps_namespace_array)`.
    pub fn compile_module(
        program: &Program,
        dep_specifiers: &[String],
        heap: &'a mut Heap,
        interner: &'a mut StringInterner,
    ) -> Result<u32, CompileError> {
        let mod_name = interner.intern("<module>");
        let mut compiler = Self {
            heap,
            interner,
            frames: vec![FnCompiler::new(mod_name, false, false, false)],
            module_dep_slots: ahash::AHashMap::new(),
            module_imports: ahash::AHashMap::new(),
        };
        compiler.cur_mut().proto.strict = true;
        compiler.cur_mut().proto.param_count = 2;

        // Parameter 0: `__kestrel_exports`, Parameter 1: `__kestrel_deps`
        let exp_k = compiler.interner.intern("__kestrel_exports");
        let deps_k = compiler.interner.intern("__kestrel_deps");
        compiler.cur_mut().declare_local(exp_k, true); // slot 0
        compiler.cur_mut().declare_local(deps_k, true); // slot 1

        // Unpack each pre-evaluated dependency namespace into a named module-local slot.
        for (idx, spec) in dep_specifiers.iter().enumerate() {
            let hidden = compiler.interner.intern(&format!("__kestrel_dep_{idx}"));
            let slot = compiler.cur_mut().declare_local(hidden, true);
            compiler.cur_mut().proto.emit(Op::GetLocal(1)); // __kestrel_deps
            compiler.cur_mut().proto.emit(Op::Int(idx as i32));
            compiler.cur_mut().proto.emit(Op::GetElem);
            compiler.cur_mut().proto.emit(Op::SetLocal(slot));
            compiler.cur_mut().proto.emit(Op::Pop);
            compiler.module_dep_slots.insert(spec.clone(), hidden);
        }

        // Link all static `import` bindings BEFORE hoisting so hoisted functions can read imports!
        for stmt in &program.body {
            if let Stmt::Import { specifiers, source } = stmt {
                let dep_key = compiler
                    .module_dep_slots
                    .get(source)
                    .copied()
                    .ok_or_else(|| CompileError(format!("Missing dependency slot for '{source}'")))?;
                for sp in specifiers {
                    match sp {
                        ImportSpecifier::Namespace(local) => {
                            let local_k = compiler.interner.intern(local);
                            let local_slot = compiler.cur_mut().declare_local(local_k, true);
                            if let VarRef::Local(dep_slot) = compiler.resolve_var(dep_key) {
                                compiler.cur_mut().proto.emit(Op::GetLocal(dep_slot));
                                compiler.cur_mut().proto.emit(Op::SetLocal(local_slot));
                                compiler.cur_mut().proto.emit(Op::Pop);
                            }
                        }
                        ImportSpecifier::Default(local) => {
                            let local_k = compiler.interner.intern(local);
                            let def_k = compiler.interner.well_known.default;
                            compiler.module_imports.insert(local_k, (dep_key, def_k));
                        }
                        ImportSpecifier::Named { imported, local } => {
                            let local_k = compiler.interner.intern(local);
                            let imp_k = compiler.interner.intern(imported);
                            compiler.module_imports.insert(local_k, (dep_key, imp_k));
                        }
                    }
                }
            }
        }

        // Hoist module-local `var`/`let`/`const`/`class`/`function` (including exported declarations).
        compiler.hoist_statements(&program.body, true)?;

        // Bind live export getters for hoisted `export function` immediately (handles circular imports!).
        for stmt in &program.body {
            match stmt {
                Stmt::ExportDecl(inner) => {
                    if let Stmt::Function(f) = inner.as_ref() {
                        if let Some(ref name) = f.name {
                            compiler.emit_live_export(name, name)?;
                        }
                    }
                }
                Stmt::ExportDefaultDecl(inner) => {
                    if let Stmt::Function(f) = inner.as_ref() {
                        if let Some(ref name) = f.name {
                            compiler.emit_live_export(name, "default")?;
                        }
                    }
                }
                _ => {}
            }
        }

        for stmt in &program.body {
            compiler.compile_stmt(stmt, None)?;
        }

        compiler.cur_mut().proto.emit(Op::GetLocal(0)); // return exports namespace
        compiler.cur_mut().proto.emit(Op::Return);

        let proto = compiler.frames.pop().unwrap().proto;
        Ok(compiler.heap.add_proto(proto))
    }

    #[inline]
    fn cur(&self) -> &FnCompiler {
        self.frames.last().unwrap()
    }

    #[inline]
    fn cur_mut(&mut self) -> &mut FnCompiler {
        self.frames.last_mut().unwrap()
    }

    fn resolve_var(&mut self, name: KeyId) -> VarRef {
        self.resolve_var_in_frame(self.frames.len() - 1, name)
    }

    fn resolve_var_in_frame(&mut self, frame_idx: usize, name: KeyId) -> VarRef {
        if let Some((slot, _)) = self.frames[frame_idx].resolve_local(name) {
            return VarRef::Local(slot);
        }
        if frame_idx == 0 {
            return VarRef::Global(name);
        }
        // Check enclosing function scopes for upvalue capture.
        match self.resolve_var_in_frame(frame_idx - 1, name) {
            VarRef::Local(slot) => {
                self.frames[frame_idx - 1].mark_captured(slot);
                let uv = self.frames[frame_idx].add_upvalue(true, slot);
                VarRef::Upvalue(uv)
            }
            VarRef::Upvalue(parent_uv) => {
                let uv = self.frames[frame_idx].add_upvalue(false, parent_uv);
                VarRef::Upvalue(uv)
            }
            VarRef::Global(k) => VarRef::Global(k),
        }
    }

    fn hoist_statements(&mut self, stmts: &[Stmt], is_top_level: bool) -> Result<(), CompileError> {
        // Pass 1: Hoist `var` bindings (as `undefined` locals in functions or globals in scripts).
        let mut var_names = Vec::new();
        collect_var_names(stmts, &mut var_names);
        for name in var_names {
            let key = self.interner.intern(&name);
            if is_top_level && self.cur().is_script {
                self.cur_mut().proto.emit(Op::DefGlobalVar(key));
            } else if self.cur().resolve_local(key).is_none() {
                let slot = self.cur_mut().declare_local(key, false);
                self.cur_mut().proto.emit(Op::Undefined);
                self.cur_mut().proto.emit(Op::SetLocal(slot));
                self.cur_mut().proto.emit(Op::Pop);
            }
        }

        // Pass 1.5: Pre-declare function/module-local `let`/`const`/`class` names so hoisted nested
        // `function` declarations can capture sibling lexical variables as upvalues!
        if !(is_top_level && self.cur().is_script) {
            for stmt in stmts {
                let effective = match stmt {
                    Stmt::ExportDecl(inner) | Stmt::ExportDefaultDecl(inner) => inner.as_ref(),
                    other => other,
                };
                match effective {
                    Stmt::VarDecl { kind, decls } if *kind != VarKind::Var => {
                        let mut lex_names = Vec::new();
                        for d in decls {
                            collect_pattern_idents(&d.pattern, &mut lex_names);
                        }
                        for name in lex_names {
                            let key = self.interner.intern(&name);
                            if self.cur().resolve_local(key).is_none() {
                                self.cur_mut().declare_local(key, *kind == VarKind::Const);
                            }
                        }
                    }
                    Stmt::Class(cls) => {
                        if let Some(ref name) = cls.name {
                            let key = self.interner.intern(name);
                            if self.cur().resolve_local(key).is_none() {
                                self.cur_mut().declare_local(key, false);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Pass 2: Hoist `function foo() {}` declarations so functions can be called before declaration!
        for stmt in stmts {
            let effective = match stmt {
                Stmt::ExportDecl(inner) | Stmt::ExportDefaultDecl(inner) => inner.as_ref(),
                other => other,
            };
            if let Stmt::Function(f) = effective {
                if let Some(ref name) = f.name {
                    let key = self.interner.intern(name);
                    if !(is_top_level && self.cur().is_script) && self.cur().resolve_local(key).is_none() {
                        self.cur_mut().declare_local(key, false);
                    }
                    self.compile_function_expr(f)?;
                    if is_top_level && self.cur().is_script {
                        self.cur_mut().proto.emit(Op::DefGlobalVar(key));
                        self.cur_mut().proto.emit(Op::SetGlobal(key));
                        self.cur_mut().proto.emit(Op::Pop);
                    } else if let Some((slot, _)) = self.cur().resolve_local(key) {
                        self.cur_mut().proto.emit(Op::SetLocal(slot));
                        self.cur_mut().proto.emit(Op::Pop);
                    }
                }
            }
        }
        Ok(())
    }

    fn emit_string_const(&mut self, s: &str) -> Result<(), CompileError> {
        let key = self.interner.intern(s);
        let idx = self.cur_mut().proto.add_const(JsValue::from_key_id(key));
        self.cur_mut().proto.emit(Op::Const(idx));
        Ok(())
    }

    fn emit_number_const(&mut self, n: f64) {
        let val = JsValue::from_f64(n);
        if let Some(i) = val.as_i32() {
            self.cur_mut().proto.emit(Op::Int(i));
        } else {
            let idx = self.cur_mut().proto.add_const(val);
            self.cur_mut().proto.emit(Op::Const(idx));
        }
    }

    fn compile_stmt(&mut self, stmt: &Stmt, label: Option<String>) -> Result<(), CompileError> {
        match stmt {
            Stmt::Empty => {}
            Stmt::Block(stmts) => {
                self.cur_mut().begin_scope();
                // Pre-declare block lexical bindings before compiling block-scoped functions.
                for s in stmts {
                    if let Stmt::VarDecl { kind, decls } = s {
                        if *kind != VarKind::Var {
                            let mut names = Vec::new();
                            for d in decls {
                                collect_pattern_idents(&d.pattern, &mut names);
                            }
                            for name in names {
                                let key = self.interner.intern(&name);
                                self.cur_mut().declare_local(key, *kind == VarKind::Const);
                            }
                        }
                    }
                }
                // Pre-hoist block-scoped function declarations cleanly
                for s in stmts {
                    if let Stmt::Function(f) = s {
                        if let Some(ref name) = f.name {
                            let key = self.interner.intern(name);
                            let slot = self.cur_mut().declare_local(key, false);
                            self.compile_function_expr(f)?;
                            self.cur_mut().proto.emit(Op::SetLocal(slot));
                            self.cur_mut().proto.emit(Op::Pop);
                        }
                    }
                }
                for s in stmts {
                    if !matches!(s, Stmt::Function(_)) {
                        self.compile_stmt(s, None)?;
                    }
                }
                self.cur_mut().end_scope();
            }
            Stmt::Expr(expr) => {
                self.compile_expr(expr)?;
                if let Some(comp_slot) = self.cur().completion_slot {
                    if self.cur().scope_depth == 0 || self.cur().is_script {
                        self.cur_mut().proto.emit(Op::SetLocal(comp_slot));
                    }
                }
                self.cur_mut().proto.emit(Op::Pop);
            }
            Stmt::VarDecl { kind, decls } => {
                for decl in decls {
                    if let Some(ref init) = decl.init {
                        let inferred = match &decl.pattern {
                            Pattern::Ident(name) => Some(name.as_str()),
                            _ => None,
                        };
                        self.compile_expr_named(init, inferred)?;
                    } else {
                        self.cur_mut().proto.emit(Op::Undefined);
                    }
                    self.compile_pattern_bind(&decl.pattern, *kind)?;
                    self.cur_mut().proto.emit(Op::Pop);
                }
            }
            Stmt::Function(_) => {
                // Already hoisted at script/function/block entry.
            }
            Stmt::Class(cls) => {
                self.compile_class_expr(cls)?;
                if let Some(ref name) = cls.name {
                    let key = self.interner.intern(name);
                    if self.cur().is_script && self.cur().scope_depth == 0 {
                        self.cur_mut().proto.emit(Op::DefGlobalVar(key));
                        self.cur_mut().proto.emit(Op::SetGlobal(key));
                    } else {
                        let slot = self.cur_mut().declare_local(key, false);
                        self.cur_mut().proto.emit(Op::SetLocal(slot));
                    }
                }
                self.cur_mut().proto.emit(Op::Pop);
            }
            Stmt::Return(expr) => {
                if let Some(e) = expr {
                    self.compile_expr(e)?;
                } else {
                    self.cur_mut().proto.emit(Op::Undefined);
                }
                self.cur_mut().proto.emit(Op::Return);
            }
            Stmt::If {
                test,
                consequent,
                alternate,
            } => {
                self.compile_expr(test)?;
                let else_jump = self.cur_mut().emit_jump(Op::JumpIfFalse(0));
                self.compile_stmt(consequent, None)?;
                if let Some(alt) = alternate {
                    let end_jump = self.cur_mut().emit_jump(Op::Jump(0));
                    self.cur_mut().patch_jump(else_jump);
                    self.compile_stmt(alt, None)?;
                    self.cur_mut().patch_jump(end_jump);
                } else {
                    self.cur_mut().patch_jump(else_jump);
                }
            }
            Stmt::While { test, body } => {
                let loop_start = self.cur().proto.ops.len() as u32;
                let scope_depth = self.cur().scope_depth;
                self.cur_mut().loops.push(LoopContext {
                    label,
                    continue_target: Some(loop_start),
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                    scope_depth,
                    is_switch: false,
                });
                self.cur_mut().proto.emit(Op::LoopCheck);
                self.compile_expr(test)?;
                let exit_jump = self.cur_mut().emit_jump(Op::JumpIfFalse(0));
                self.compile_stmt(body, None)?;
                self.cur_mut().proto.emit(Op::Jump(loop_start));
                self.cur_mut().patch_jump(exit_jump);
                let ctx = self.cur_mut().loops.pop().unwrap();
                for bp in ctx.break_patches {
                    self.cur_mut().patch_jump(bp);
                }
            }
            Stmt::DoWhile { body, test } => {
                let loop_start = self.cur().proto.ops.len() as u32;
                let scope_depth = self.cur().scope_depth;
                self.cur_mut().loops.push(LoopContext {
                    label,
                    continue_target: None,
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                    scope_depth,
                    is_switch: false,
                });
                self.cur_mut().proto.emit(Op::LoopCheck);
                self.compile_stmt(body, None)?;
                let test_pc = self.cur().proto.ops.len() as u32;
                let cont_patches: Vec<u32> =
                    std::mem::take(&mut self.cur_mut().loops.last_mut().unwrap().continue_patches);
                for cp in cont_patches {
                    self.cur_mut().patch_jump_to(cp, test_pc);
                }
                self.compile_expr(test)?;
                self.cur_mut().proto.emit(Op::JumpIfTrue(loop_start));
                let ctx = self.cur_mut().loops.pop().unwrap();
                for bp in ctx.break_patches {
                    self.cur_mut().patch_jump(bp);
                }
            }
            Stmt::For {
                init,
                test,
                update,
                body,
            } => {
                self.cur_mut().begin_scope();
                let mut let_slots: Vec<u16> = Vec::new();
                if let Some(init) = init {
                    match init {
                        ForInit::Var(kind, decls) => {
                            for d in decls {
                                if let Some(ref e) = d.init {
                                    self.compile_expr(e)?;
                                } else {
                                    self.cur_mut().proto.emit(Op::Undefined);
                                }
                                self.compile_pattern_bind(&d.pattern, *kind)?;
                                self.cur_mut().proto.emit(Op::Pop);
                                if *kind == VarKind::Let {
                                    let mut names = Vec::new();
                                    collect_pattern_idents(&d.pattern, &mut names);
                                    for name in names {
                                        let k = self.interner.intern(&name);
                                        if let Some((slot, _)) = self.cur().resolve_local(k) {
                                            let_slots.push(slot);
                                        }
                                    }
                                }
                            }
                        }
                        ForInit::Expr(e) => {
                            self.compile_expr(e)?;
                            self.cur_mut().proto.emit(Op::Pop);
                        }
                    }
                }

                let cond_pc = self.cur().proto.ops.len() as u32;
                let scope_depth = self.cur().scope_depth;
                self.cur_mut().loops.push(LoopContext {
                    label,
                    continue_target: None,
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                    scope_depth,
                    is_switch: false,
                });

                self.cur_mut().proto.emit(Op::LoopCheck);
                let exit_jump = if let Some(t) = test {
                    self.compile_expr(t)?;
                    Some(self.cur_mut().emit_jump(Op::JumpIfFalse(0)))
                } else {
                    None
                };

                self.compile_stmt(body, None)?;

                let update_pc = self.cur().proto.ops.len() as u32;
                let cont_patches: Vec<u32> =
                    std::mem::take(&mut self.cur_mut().loops.last_mut().unwrap().continue_patches);
                for cp in cont_patches {
                    self.cur_mut().patch_jump_to(cp, update_pc);
                }

                // Close captured `for (let i = ...)` loop variable per iteration so closures get fresh values!
                for &slot in &let_slots {
                    self.cur_mut().proto.emit(Op::CloseUpvalue(slot));
                }

                if let Some(upd) = update {
                    self.compile_expr(upd)?;
                    self.cur_mut().proto.emit(Op::Pop);
                }
                self.cur_mut().proto.emit(Op::Jump(cond_pc));

                if let Some(ej) = exit_jump {
                    self.cur_mut().patch_jump(ej);
                }
                let ctx = self.cur_mut().loops.pop().unwrap();
                for bp in ctx.break_patches {
                    self.cur_mut().patch_jump(bp);
                }
                self.cur_mut().end_scope();
            }
            Stmt::ForIn { left, right, body } => {
                self.cur_mut().begin_scope();
                self.compile_expr(right)?;
                self.cur_mut().proto.emit(Op::ForInKeys);
                let keys_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(keys_slot));
                self.cur_mut().proto.emit(Op::Pop);

                let idx_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::Int(0));
                self.cur_mut().proto.emit(Op::SetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::Pop);

                let loop_start = self.cur().proto.ops.len() as u32;
                let scope_depth = self.cur().scope_depth;
                self.cur_mut().loops.push(LoopContext {
                    label,
                    continue_target: None,
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                    scope_depth,
                    is_switch: false,
                });

                self.cur_mut().proto.emit(Op::LoopCheck);
                self.cur_mut().proto.emit(Op::GetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::GetLocal(keys_slot));
                let len_key = self.interner.well_known.length;
                let ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::GetProp { key: len_key, ic });
                self.cur_mut().proto.emit(Op::Lt);
                let exit_jump = self.cur_mut().emit_jump(Op::JumpIfFalse(0));

                // Fetch `keys[idx]`
                self.cur_mut().proto.emit(Op::GetLocal(keys_slot));
                self.cur_mut().proto.emit(Op::GetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::GetElem);

                self.cur_mut().begin_scope();
                self.compile_for_left_bind(left)?;
                self.compile_stmt(body, None)?;
                self.cur_mut().end_scope();

                let inc_pc = self.cur().proto.ops.len() as u32;
                let cont_patches: Vec<u32> =
                    std::mem::take(&mut self.cur_mut().loops.last_mut().unwrap().continue_patches);
                for cp in cont_patches {
                    self.cur_mut().patch_jump_to(cp, inc_pc);
                }
                self.cur_mut().proto.emit(Op::GetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::Int(1));
                self.cur_mut().proto.emit(Op::Add);
                self.cur_mut().proto.emit(Op::SetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::Pop);
                self.cur_mut().proto.emit(Op::Jump(loop_start));

                self.cur_mut().patch_jump(exit_jump);
                let ctx = self.cur_mut().loops.pop().unwrap();
                for bp in ctx.break_patches {
                    self.cur_mut().patch_jump(bp);
                }
                self.cur_mut().end_scope();
            }
            Stmt::ForOf { left, right, body } => {
                self.cur_mut().begin_scope();
                self.compile_expr(right)?;
                self.cur_mut().proto.emit(Op::GetIterator);
                let iter_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(iter_slot));
                self.cur_mut().proto.emit(Op::Pop);

                let loop_start = self.cur().proto.ops.len() as u32;
                let scope_depth = self.cur().scope_depth;
                self.cur_mut().loops.push(LoopContext {
                    label,
                    continue_target: Some(loop_start),
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                    scope_depth,
                    is_switch: false,
                });

                self.cur_mut().proto.emit(Op::LoopCheck);
                self.cur_mut().proto.emit(Op::GetLocal(iter_slot));
                self.cur_mut().proto.emit(Op::IteratorNext);
                // Stack: [iter, value, done_bool]
                let exit_jump = self.cur_mut().emit_jump(Op::JumpIfTrue(0));
                // Stack: [iter, value] -> bind value, drop iter
                self.cur_mut().begin_scope();
                self.compile_for_left_bind(left)?;
                self.cur_mut().proto.emit(Op::Pop); // pop iter
                self.compile_stmt(body, None)?;
                self.cur_mut().end_scope();
                self.cur_mut().proto.emit(Op::Jump(loop_start));

                self.cur_mut().patch_jump(exit_jump);
                self.cur_mut().proto.emit(Op::Pop); // pop value
                self.cur_mut().proto.emit(Op::Pop); // pop iter
                let ctx = self.cur_mut().loops.pop().unwrap();
                for bp in ctx.break_patches {
                    self.cur_mut().patch_jump(bp);
                }
                self.cur_mut().end_scope();
            }
            Stmt::Switch {
                discriminant,
                cases,
            } => {
                self.cur_mut().begin_scope();
                self.compile_expr(discriminant)?;
                let disc_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(disc_slot));
                self.cur_mut().proto.emit(Op::Pop);

                let scope_depth = self.cur().scope_depth;
                self.cur_mut().loops.push(LoopContext {
                    label,
                    continue_target: None,
                    continue_patches: Vec::new(),
                    break_patches: Vec::new(),
                    scope_depth,
                    is_switch: true,
                });

                let mut case_jumps: Vec<(usize, u32)> = Vec::new();
                let mut default_idx: Option<usize> = None;
                for (i, c) in cases.iter().enumerate() {
                    if let Some(ref test) = c.test {
                        self.cur_mut().proto.emit(Op::GetLocal(disc_slot));
                        self.compile_expr(test)?;
                        self.cur_mut().proto.emit(Op::StrictEq);
                        let j = self.cur_mut().emit_jump(Op::JumpIfTrue(0));
                        case_jumps.push((i, j));
                    } else {
                        default_idx = Some(i);
                    }
                }
                let default_or_end = self.cur_mut().emit_jump(Op::Jump(0));

                let mut body_pcs = vec![0u32; cases.len()];
                for (i, c) in cases.iter().enumerate() {
                    body_pcs[i] = self.cur().proto.ops.len() as u32;
                    for s in &c.consequent {
                        self.compile_stmt(s, None)?;
                    }
                }
                let end_pc = self.cur().proto.ops.len() as u32;

                for (i, j) in case_jumps {
                    self.cur_mut().patch_jump_to(j, body_pcs[i]);
                }
                if let Some(di) = default_idx {
                    self.cur_mut().patch_jump_to(default_or_end, body_pcs[di]);
                } else {
                    self.cur_mut().patch_jump_to(default_or_end, end_pc);
                }

                let ctx = self.cur_mut().loops.pop().unwrap();
                for bp in ctx.break_patches {
                    self.cur_mut().patch_jump_to(bp, end_pc);
                }
                self.cur_mut().end_scope();
            }
            Stmt::Break(lbl) => {
                let target_idx = self.find_break_loop(lbl.as_deref())?;
                let target_depth = self.cur().loops[target_idx].scope_depth;
                self.close_upvalues_above(target_depth);
                let j = self.cur_mut().emit_jump(Op::Jump(0));
                self.cur_mut().loops[target_idx].break_patches.push(j);
            }
            Stmt::Continue(lbl) => {
                let target_idx = self.find_continue_loop(lbl.as_deref())?;
                let target_depth = self.cur().loops[target_idx].scope_depth;
                self.close_upvalues_above(target_depth);
                if let Some(target_pc) = self.cur().loops[target_idx].continue_target {
                    self.cur_mut().proto.emit(Op::Jump(target_pc));
                } else {
                    let j = self.cur_mut().emit_jump(Op::Jump(0));
                    self.cur_mut().loops[target_idx].continue_patches.push(j);
                }
            }
            Stmt::Labeled { label: lbl, body } => {
                if matches!(
                    body.as_ref(),
                    Stmt::While { .. }
                        | Stmt::DoWhile { .. }
                        | Stmt::For { .. }
                        | Stmt::ForIn { .. }
                        | Stmt::ForOf { .. }
                        | Stmt::Switch { .. }
                ) {
                    self.compile_stmt(body, Some(lbl.clone()))?;
                } else {
                    let scope_depth = self.cur().scope_depth;
                    self.cur_mut().loops.push(LoopContext {
                        label: Some(lbl.clone()),
                        continue_target: None,
                        continue_patches: Vec::new(),
                        break_patches: Vec::new(),
                        scope_depth,
                        is_switch: true,
                    });
                    self.compile_stmt(body, None)?;
                    let ctx = self.cur_mut().loops.pop().unwrap();
                    for bp in ctx.break_patches {
                        self.cur_mut().patch_jump(bp);
                    }
                }
            }
            Stmt::Throw(expr) => {
                self.compile_expr(expr)?;
                self.cur_mut().proto.emit(Op::Throw);
            }
            Stmt::Try {
                block,
                catch_param,
                catch_block,
                finally_block,
            } => {
                let try_start = self.cur().proto.ops.len() as u32;
                let has_finally = finally_block.is_some();
                if has_finally {
                    self.cur_mut().pending_finally_depth += 1;
                }
                self.cur_mut().begin_scope();
                for s in block {
                    self.compile_stmt(s, None)?;
                }
                self.cur_mut().end_scope();
                let try_end = self.cur().proto.ops.len() as u32;
                let jump_after_try = self.cur_mut().emit_jump(Op::Jump(0));

                let catch_pc = if let Some(c_stmts) = catch_block {
                    let pc = self.cur().proto.ops.len() as u32;
                    self.cur_mut().begin_scope();
                    // VM pushes thrown exception value onto stack on entering catch_pc.
                    if let Some(ref pat) = catch_param {
                        self.compile_pattern_bind(pat, VarKind::Let)?;
                    }
                    self.cur_mut().proto.emit(Op::Pop);
                    for s in c_stmts {
                        self.compile_stmt(s, None)?;
                    }
                    self.cur_mut().end_scope();
                    Some(pc)
                } else {
                    None
                };
                let catch_end = self.cur().proto.ops.len() as u32;
                let jump_after_catch = if catch_pc.is_some() {
                    Some(self.cur_mut().emit_jump(Op::Jump(0)))
                } else {
                    None
                };

                let finally_pc = if let Some(f_stmts) = finally_block {
                    let pc = self.cur().proto.ops.len() as u32;
                    self.cur_mut().patch_jump_to(jump_after_try, pc);
                    if let Some(jc) = jump_after_catch {
                        self.cur_mut().patch_jump_to(jc, pc);
                    }
                    self.cur_mut().begin_scope();
                    for s in f_stmts {
                        self.compile_stmt(s, None)?;
                    }
                    self.cur_mut().end_scope();
                    self.cur_mut().proto.emit(Op::EndFinally);
                    self.cur_mut().pending_finally_depth -= 1;
                    Some(pc)
                } else {
                    let end_pc = self.cur().proto.ops.len() as u32;
                    self.cur_mut().patch_jump_to(jump_after_try, end_pc);
                    if let Some(jc) = jump_after_catch {
                        self.cur_mut().patch_jump_to(jc, end_pc);
                    }
                    None
                };

                self.cur_mut().proto.handlers.push(ExceptionHandler {
                    try_start,
                    try_end,
                    catch_pc,
                    finally_pc,
                    stack_depth: 0,
                });
                if let (Some(cpc), Some(fpc)) = (catch_pc, finally_pc) {
                    self.cur_mut().proto.handlers.push(ExceptionHandler {
                        try_start: cpc,
                        try_end: catch_end,
                        catch_pc: None,
                        finally_pc: Some(fpc),
                        stack_depth: 0,
                    });
                }
            }
            Stmt::Import { .. } => {
                // Static import bindings are pre-linked at module entry in `compile_module`.
            }
            Stmt::ExportDecl(inner) => {
                self.compile_stmt(inner, None)?;
                match inner.as_ref() {
                    Stmt::VarDecl { decls, .. } => {
                        let mut names = Vec::new();
                        for d in decls {
                            collect_pattern_idents(&d.pattern, &mut names);
                        }
                        for name in names {
                            self.emit_live_export(&name, &name)?;
                        }
                    }
                    Stmt::Function(f) => {
                        if let Some(ref name) = f.name {
                            self.emit_live_export(name, name)?;
                        }
                    }
                    Stmt::Class(cls) => {
                        if let Some(ref name) = cls.name {
                            self.emit_live_export(name, name)?;
                        }
                    }
                    _ => {}
                }
            }
            Stmt::ExportDefaultExpr(expr) => {
                self.cur_mut().proto.emit(Op::GetLocal(0)); // __kestrel_exports
                self.compile_expr(expr)?;
                let def_k = self.interner.well_known.default;
                let ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::SetProp { key: def_k, ic });
                self.cur_mut().proto.emit(Op::Pop);
            }
            Stmt::ExportDefaultDecl(inner) => match inner.as_ref() {
                Stmt::Function(f) => {
                    if let Some(ref name) = f.name {
                        self.compile_stmt(inner, None)?;
                        self.emit_live_export(name, "default")?;
                    } else {
                        self.cur_mut().proto.emit(Op::GetLocal(0));
                        self.compile_function_expr(f)?;
                        let def_k = self.interner.well_known.default;
                        let ic = self.cur_mut().proto.alloc_ic();
                        self.cur_mut().proto.emit(Op::SetProp { key: def_k, ic });
                        self.cur_mut().proto.emit(Op::Pop);
                    }
                }
                Stmt::Class(cls) => {
                    if let Some(ref name) = cls.name {
                        self.compile_stmt(inner, None)?;
                        self.emit_live_export(name, "default")?;
                    } else {
                        self.cur_mut().proto.emit(Op::GetLocal(0));
                        self.compile_class_expr(cls)?;
                        let def_k = self.interner.well_known.default;
                        let ic = self.cur_mut().proto.alloc_ic();
                        self.cur_mut().proto.emit(Op::SetProp { key: def_k, ic });
                        self.cur_mut().proto.emit(Op::Pop);
                    }
                }
                _ => self.compile_stmt(inner, None)?,
            },
            Stmt::ExportNamed { specifiers, source } => {
                if let Some(src) = source {
                    let dep_key = self.module_dep_slots.get(src).copied().ok_or_else(|| {
                        CompileError(format!("Unresolved re-export dependency '{src}'"))
                    })?;
                    for sp in specifiers {
                        self.emit_reexport_getter(dep_key, &sp.local, &sp.exported)?;
                    }
                } else {
                    for sp in specifiers {
                        self.emit_live_export(&sp.local, &sp.exported)?;
                    }
                }
            }
            Stmt::ExportAll { exported, source } => {
                let dep_key = self.module_dep_slots.get(source).copied().ok_or_else(|| {
                    CompileError(format!("Unresolved export * dependency '{source}'"))
                })?;
                if let Some(ns_name) = exported {
                    self.cur_mut().proto.emit(Op::GetLocal(0)); // __kestrel_exports
                    if let VarRef::Local(slot) = self.resolve_var(dep_key) {
                        self.cur_mut().proto.emit(Op::GetLocal(slot));
                    } else {
                        self.cur_mut().proto.emit(Op::Undefined);
                    }
                    let exp_k = self.interner.intern(ns_name);
                    let ic = self.cur_mut().proto.alloc_ic();
                    self.cur_mut().proto.emit(Op::SetProp { key: exp_k, ic });
                    self.cur_mut().proto.emit(Op::Pop);
                } else {
                    self.cur_mut().proto.emit(Op::GetLocal(0)); // __kestrel_exports
                    if let VarRef::Local(slot) = self.resolve_var(dep_key) {
                        self.cur_mut().proto.emit(Op::GetLocal(slot));
                    } else {
                        self.cur_mut().proto.emit(Op::Undefined);
                    }
                    self.cur_mut().proto.emit(Op::ExportStar);
                }
            }
        }
        Ok(())
    }

    /// Emit a live getter closure `() => local_name` bound onto `__kestrel_exports[export_name]`.
    fn emit_live_export(
        &mut self,
        local_name: &str,
        export_name: &str,
    ) -> Result<(), CompileError> {
        let getter_fn = FunctionDecl {
            name: None,
            params: Vec::new(),
            body: vec![Stmt::Return(Some(Expr::Ident(local_name.to_owned())))],
            is_async: false,
            is_arrow: true,
        };
        self.cur_mut().proto.emit(Op::GetLocal(0)); // __kestrel_exports
        self.compile_function_expr(&getter_fn)?;
        let exp_key = self.interner.intern(export_name);
        self.cur_mut().proto.emit(Op::ExportLiveBinding(exp_key));
        Ok(())
    }

    /// Emit a live forwarding getter `() => dep_ns[imported_name]` bound onto `__kestrel_exports[export_name]`.
    fn emit_reexport_getter(
        &mut self,
        dep_slot_key: KeyId,
        imported_name: &str,
        export_name: &str,
    ) -> Result<(), CompileError> {
        let dep_var_name = self.interner.resolve(dep_slot_key).to_owned();
        let getter_fn = FunctionDecl {
            name: None,
            params: Vec::new(),
            body: vec![Stmt::Return(Some(Expr::Member {
                object: Box::new(Expr::Ident(dep_var_name)),
                property: imported_name.to_owned(),
                optional: false,
            }))],
            is_async: false,
            is_arrow: true,
        };
        self.cur_mut().proto.emit(Op::GetLocal(0)); // __kestrel_exports
        self.compile_function_expr(&getter_fn)?;
        let exp_key = self.interner.intern(export_name);
        self.cur_mut().proto.emit(Op::ExportLiveBinding(exp_key));
        Ok(())
    }

    fn close_upvalues_above(&mut self, target_depth: u32) {
        let slots: Vec<u16> = self
            .cur()
            .locals
            .iter()
            .rev()
            .take_while(|l| l.depth > target_depth)
            .filter(|l| l.is_captured)
            .map(|l| l.slot)
            .collect();
        for slot in slots {
            self.cur_mut().proto.emit(Op::CloseUpvalue(slot));
        }
    }

    fn find_break_loop(&self, label: Option<&str>) -> Result<usize, CompileError> {
        let loops = &self.cur().loops;
        if let Some(lbl) = label {
            loops
                .iter()
                .rposition(|l| l.label.as_deref() == Some(lbl))
                .ok_or_else(|| CompileError(format!("Undefined break label '{lbl}'")))
        } else {
            loops
                .len()
                .checked_sub(1)
                .ok_or_else(|| CompileError("Illegal break statement".into()))
        }
    }

    fn find_continue_loop(&self, label: Option<&str>) -> Result<usize, CompileError> {
        let loops = &self.cur().loops;
        if let Some(lbl) = label {
            loops
                .iter()
                .rposition(|l| !l.is_switch && l.label.as_deref() == Some(lbl))
                .ok_or_else(|| CompileError(format!("Undefined continue label '{lbl}'")))
        } else {
            loops
                .iter()
                .rposition(|l| !l.is_switch)
                .ok_or_else(|| CompileError("Illegal continue statement".into()))
        }
    }

    fn compile_for_left_bind(&mut self, left: &ForLeft) -> Result<(), CompileError> {
        // Expects value to bind on top of stack; leaves stack popped.
        match left {
            ForLeft::Var(kind, pat) => {
                self.compile_pattern_bind(pat, *kind)?;
                self.cur_mut().proto.emit(Op::Pop);
            }
            ForLeft::Target(Expr::Ident(name)) => {
                let key = self.interner.intern(name);
                match self.resolve_var(key) {
                    VarRef::Local(slot) => {
                        self.cur_mut().proto.emit(Op::SetLocal(slot));
                    }
                    VarRef::Upvalue(uv) => {
                        self.cur_mut().proto.emit(Op::SetUpvalue(uv));
                    }
                    VarRef::Global(k) => {
                        self.cur_mut().proto.emit(Op::SetGlobal(k));
                    }
                }
                self.cur_mut().proto.emit(Op::Pop);
            }
            ForLeft::Target(Expr::Member {
                object, property, ..
            }) => {
                let tmp = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(tmp));
                self.cur_mut().proto.emit(Op::Pop);
                self.compile_expr(object)?;
                self.cur_mut().proto.emit(Op::GetLocal(tmp));
                let key = self.interner.intern(property);
                let ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::SetProp { key, ic });
                self.cur_mut().proto.emit(Op::Pop);
            }
            _ => {
                self.cur_mut().proto.emit(Op::Pop);
            }
        }
        Ok(())
    }

    /// Binds the value currently on top of stack to `pattern`, leaving the original value on top of stack.
    fn compile_pattern_bind(&mut self, pattern: &Pattern, kind: VarKind) -> Result<(), CompileError> {
        match pattern {
            Pattern::Ident(name) => {
                let key = self.interner.intern(name);
                if kind == VarKind::Var && self.cur().is_script && self.cur().scope_depth == 0 {
                    self.cur_mut().proto.emit(Op::DefGlobalVar(key));
                    self.cur_mut().proto.emit(Op::SetGlobal(key));
                } else if self.cur().is_script && self.cur().scope_depth == 0 {
                    // Top-level script `let`/`const` stored on global object for cross-script visibility
                    // (e.g., `<script>const x = 1;</script><script>x + 1</script>` in web pages!).
                    self.cur_mut().proto.emit(Op::DefGlobalVar(key));
                    self.cur_mut().proto.emit(Op::SetGlobal(key));
                } else if kind == VarKind::Var {
                    let slot = match self.cur().resolve_local(key) {
                        Some((s, _)) => s,
                        None => self.cur_mut().declare_local(key, false),
                    };
                    self.cur_mut().proto.emit(Op::SetLocal(slot));
                } else {
                    let slot = self.cur_mut().declare_local(key, kind == VarKind::Const);
                    self.cur_mut().proto.emit(Op::SetLocal(slot));
                }
            }
            Pattern::Assign { left, default } => {
                let skip = self.cur_mut().emit_jump(Op::JumpIfNotUndefined(0));
                self.cur_mut().proto.emit(Op::Pop);
                self.compile_expr(default)?;
                self.cur_mut().patch_jump(skip);
                self.compile_pattern_bind(left, kind)?;
            }
            Pattern::Array { elements, rest } => {
                // Keep original value on stack, iterate a copy.
                self.cur_mut().proto.emit(Op::Dup);
                self.cur_mut().proto.emit(Op::GetIterator);
                for elem in elements {
                    self.cur_mut().proto.emit(Op::IteratorNext);
                    // Stack: [..., orig, iter, val, done]
                    self.cur_mut().proto.emit(Op::Pop); // discard done (val is undefined when done)
                    if let Some(pat) = elem {
                        self.compile_pattern_bind(pat, kind)?;
                    }
                    self.cur_mut().proto.emit(Op::Pop); // pop val, leaving iter on top
                }
                if let Some(rest_pat) = rest {
                    self.cur_mut().proto.emit(Op::IteratorRest);
                    self.compile_pattern_bind(rest_pat, kind)?;
                    self.cur_mut().proto.emit(Op::Pop);
                } else {
                    self.cur_mut().proto.emit(Op::Pop); // pop iter
                }
            }
            Pattern::Object { properties, rest } => {
                let mut exclude_keys = Vec::new();
                for prop in properties {
                    self.cur_mut().proto.emit(Op::Dup);
                    match &prop.key {
                        PropKey::Ident(s) | PropKey::String(s) => {
                            let k = self.interner.intern(s);
                            exclude_keys.push(k);
                            let ic = self.cur_mut().proto.alloc_ic();
                            self.cur_mut().proto.emit(Op::GetProp { key: k, ic });
                        }
                        PropKey::Number(n) => {
                            let s = crate::value::format_js_number(*n);
                            let k = self.interner.intern(&s);
                            exclude_keys.push(k);
                            let ic = self.cur_mut().proto.alloc_ic();
                            self.cur_mut().proto.emit(Op::GetProp { key: k, ic });
                        }
                        PropKey::Computed(expr) => {
                            self.compile_expr(expr)?;
                            self.cur_mut().proto.emit(Op::GetElem);
                        }
                    }
                    self.compile_pattern_bind(&prop.value, kind)?;
                    self.cur_mut().proto.emit(Op::Pop);
                }
                if let Some(rest_pat) = rest {
                    self.cur_mut().proto.emit(Op::Dup);
                    for k in &exclude_keys {
                        let idx = self.cur_mut().proto.add_const(JsValue::from_key_id(*k));
                        self.cur_mut().proto.emit(Op::Const(idx));
                    }
                    self.cur_mut()
                        .proto
                        .emit(Op::ObjectRest(exclude_keys.len() as u16));
                    self.compile_pattern_bind(rest_pat, kind)?;
                    self.cur_mut().proto.emit(Op::Pop);
                }
            }
        }
        Ok(())
    }

    fn compile_function_expr(&mut self, func: &FunctionDecl) -> Result<(), CompileError> {
        self.compile_function_expr_named(func, None)
    }

    fn compile_function_expr_named(
        &mut self,
        func: &FunctionDecl,
        inferred_name: Option<&str>,
    ) -> Result<(), CompileError> {
        let effective_name = func
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(inferred_name)
            .unwrap_or("");
        let fn_name = self.interner.intern(effective_name);
        let mut child = FnCompiler::new(fn_name, false, func.is_arrow, func.is_async);
        child.proto.strict = self.cur().proto.strict;
        if let Some(Stmt::Expr(Expr::String(s))) = func.body.first() {
            if s == "use strict" {
                child.proto.strict = true;
            }
        }
        let has_rest = func.params.last().is_some_and(|p| p.rest);
        let fixed_params = if has_rest {
            func.params.len() - 1
        } else {
            func.params.len()
        };
        child.proto.param_count = fixed_params as u16;
        self.frames.push(child);

        // Allocate parameter slots 0..param_count first (VM populates slots 0..argc before entering).
        let mut complex_params: Vec<(u16, Pattern)> = Vec::new();
        for param in func.params.iter().take(fixed_params) {
            match &param.pattern {
                Pattern::Ident(name) => {
                    let key = self.interner.intern(name);
                    self.cur_mut().declare_local(key, false);
                }
                other => {
                    let tmp = self.cur_mut().alloc_temp_slot();
                    complex_params.push((tmp, other.clone()));
                }
            }
        }

        // Bind complex / default / destructured parameters.
        for (tmp_slot, pat) in complex_params {
            self.cur_mut().proto.emit(Op::GetLocal(tmp_slot));
            self.compile_pattern_bind(&pat, VarKind::Let)?;
            self.cur_mut().proto.emit(Op::Pop);
        }

        // Bind rest parameter `...args` via `arguments.slice(fixed_params)`!
        if has_rest {
            let rest_param = func.params.last().unwrap();
            self.cur_mut().proto.emit(Op::GetArguments);
            let slice_key = self.interner.intern("slice");
            let ic = self.cur_mut().proto.alloc_ic();
            self.cur_mut().proto.emit(Op::Dup);
            self.cur_mut().proto.emit(Op::GetProp { key: slice_key, ic });
            self.cur_mut().proto.emit(Op::Int(fixed_params as i32));
            self.cur_mut().proto.emit(Op::CallMethod(1));
            self.compile_pattern_bind(&rest_param.pattern, VarKind::Let)?;
            self.cur_mut().proto.emit(Op::Pop);
        }

        // Hoist `var` and nested `function` declarations inside function body.
        self.hoist_statements(&func.body, false)?;
        for stmt in &func.body {
            self.compile_stmt(stmt, None)?;
        }
        self.cur_mut().proto.emit(Op::Undefined);
        self.cur_mut().proto.emit(Op::Return);

        let finished = self.frames.pop().unwrap().proto;
        let proto_idx = self.heap.add_proto(finished);
        self.cur_mut().proto.emit(Op::MakeClosure {
            proto_idx,
            capture_this: func.is_arrow,
            is_constructor: !func.is_arrow && !func.is_async,
            is_async: func.is_async,
        });
        Ok(())
    }

    fn compile_class_expr(&mut self, cls: &ClassDecl) -> Result<(), CompileError> {
        self.compile_class_expr_named(cls, None)
    }

    fn compile_class_expr_named(
        &mut self,
        cls: &ClassDecl,
        inferred_name: Option<&str>,
    ) -> Result<(), CompileError> {
        // Compile constructor (injecting instance field initializers at top of constructor body).
        let ctor_method = cls
            .methods
            .iter()
            .find(|m| !m.is_static && m.kind == MethodKind::Constructor);
        let instance_field_stmts: Vec<Stmt> = cls
            .fields
            .iter()
            .filter(|f| !f.is_static)
            .map(|f| {
                let rhs = f.init.clone().unwrap_or(Expr::Undefined);
                let lhs = match &f.key {
                    PropKey::Ident(s) | PropKey::String(s) => Expr::Member {
                        object: Box::new(Expr::This),
                        property: s.clone(),
                        optional: false,
                    },
                    PropKey::Number(n) => Expr::ComputedMember {
                        object: Box::new(Expr::This),
                        index: Box::new(Expr::Number(*n)),
                        optional: false,
                    },
                    PropKey::Computed(e) => Expr::ComputedMember {
                        object: Box::new(Expr::This),
                        index: e.clone(),
                        optional: false,
                    },
                };
                Stmt::Expr(Expr::Assign {
                    op: AssignOp::Assign,
                    left: Box::new(lhs),
                    right: Box::new(rhs),
                })
            })
            .collect();

        let effective_cls_name = cls
            .name
            .clone()
            .or_else(|| inferred_name.map(str::to_owned));

        let ctor_decl = if let Some(m) = ctor_method {
            let mut body = instance_field_stmts;
            body.extend(m.func.body.clone());
            FunctionDecl {
                name: effective_cls_name,
                params: m.func.params.clone(),
                body,
                is_async: false,
                is_arrow: false,
            }
        } else {
            let mut body = Vec::new();
            if cls.super_class.is_some() {
                body.push(Stmt::Expr(Expr::Call {
                    callee: Box::new(Expr::SuperProp("constructor".into())),
                    args: vec![CallArg::Spread(Expr::Ident("arguments".into()))],
                    optional: false,
                }));
            }
            body.extend(instance_field_stmts);
            FunctionDecl {
                name: effective_cls_name,
                params: Vec::new(),
                body,
                is_async: false,
                is_arrow: false,
            }
        };

        let has_super = cls.super_class.is_some();
        if let Some(ref sup) = cls.super_class {
            self.compile_expr(sup)?;
        }
        self.compile_function_expr(&ctor_decl)?;
        // Stack: `[super_cls?], ctor` -> `SetupClass` sets up `ctor.prototype` & inheritance, leaves `ctor` on stack.
        self.cur_mut().proto.emit(Op::SetupClass { has_super });

        // Attach prototype methods & static methods/fields (non-enumerable per ES2024).
        let proto_key = self.interner.well_known.prototype;
        for m in &cls.methods {
            if !m.is_static && m.kind == MethodKind::Constructor {
                continue;
            }
            self.cur_mut().proto.emit(Op::Dup); // dup ctor
            if !m.is_static {
                let ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::GetProp { key: proto_key, ic });
            }
            let method_name: Option<String> = match (&m.key, m.kind) {
                (PropKey::Ident(s) | PropKey::String(s), MethodKind::Get) => {
                    Some(format!("get {s}"))
                }
                (PropKey::Ident(s) | PropKey::String(s), MethodKind::Set) => {
                    Some(format!("set {s}"))
                }
                (PropKey::Ident(s) | PropKey::String(s), _) => Some(s.clone()),
                (PropKey::Number(n), MethodKind::Get) => {
                    Some(format!("get {}", crate::value::format_js_number(*n)))
                }
                (PropKey::Number(n), MethodKind::Set) => {
                    Some(format!("set {}", crate::value::format_js_number(*n)))
                }
                (PropKey::Number(n), _) => Some(crate::value::format_js_number(*n)),
                (PropKey::Computed(_), _) => None,
            };
            self.compile_function_expr_named(&m.func, method_name.as_deref())?;
            match (&m.key, m.kind) {
                (PropKey::Ident(s) | PropKey::String(s), MethodKind::Get) => {
                    let k = self.interner.intern(s);
                    self.cur_mut().proto.emit(Op::DefineAccessorProp {
                        key: k,
                        is_getter: true,
                        enumerable: false,
                    });
                }
                (PropKey::Ident(s) | PropKey::String(s), MethodKind::Set) => {
                    let k = self.interner.intern(s);
                    self.cur_mut().proto.emit(Op::DefineAccessorProp {
                        key: k,
                        is_getter: false,
                        enumerable: false,
                    });
                }
                (PropKey::Ident(s) | PropKey::String(s), _) => {
                    let k = self.interner.intern(s);
                    self.cur_mut().proto.emit(Op::DefineMethodProp(k));
                }
                (PropKey::Number(n), MethodKind::Get) => {
                    let k = self.interner.intern(&crate::value::format_js_number(*n));
                    self.cur_mut().proto.emit(Op::DefineAccessorProp {
                        key: k,
                        is_getter: true,
                        enumerable: false,
                    });
                }
                (PropKey::Number(n), MethodKind::Set) => {
                    let k = self.interner.intern(&crate::value::format_js_number(*n));
                    self.cur_mut().proto.emit(Op::DefineAccessorProp {
                        key: k,
                        is_getter: false,
                        enumerable: false,
                    });
                }
                (PropKey::Number(n), _) => {
                    let k = self.interner.intern(&crate::value::format_js_number(*n));
                    self.cur_mut().proto.emit(Op::DefineMethodProp(k));
                }
                (PropKey::Computed(e), MethodKind::Get) => {
                    let fn_slot = self.cur_mut().alloc_temp_slot();
                    self.cur_mut().proto.emit(Op::SetLocal(fn_slot));
                    self.cur_mut().proto.emit(Op::Pop);
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::GetLocal(fn_slot));
                    self.cur_mut().proto.emit(Op::DefineComputedAccessor {
                        is_getter: true,
                        enumerable: false,
                    });
                }
                (PropKey::Computed(e), MethodKind::Set) => {
                    let fn_slot = self.cur_mut().alloc_temp_slot();
                    self.cur_mut().proto.emit(Op::SetLocal(fn_slot));
                    self.cur_mut().proto.emit(Op::Pop);
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::GetLocal(fn_slot));
                    self.cur_mut().proto.emit(Op::DefineComputedAccessor {
                        is_getter: false,
                        enumerable: false,
                    });
                }
                (PropKey::Computed(e), _) => {
                    let fn_slot = self.cur_mut().alloc_temp_slot();
                    self.cur_mut().proto.emit(Op::SetLocal(fn_slot));
                    self.cur_mut().proto.emit(Op::Pop);
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::GetLocal(fn_slot));
                    self.cur_mut().proto.emit(Op::DefineComputedMethodProp);
                }
            }
            self.cur_mut().proto.emit(Op::Pop); // pop target (ctor or ctor.prototype)
        }

        for f in cls.fields.iter().filter(|f| f.is_static) {
            self.cur_mut().proto.emit(Op::Dup);
            if let Some(ref init) = f.init {
                self.compile_expr(init)?;
            } else {
                self.cur_mut().proto.emit(Op::Undefined);
            }
            match &f.key {
                PropKey::Ident(s) | PropKey::String(s) => {
                    let k = self.interner.intern(s);
                    self.cur_mut().proto.emit(Op::DefineDataProp(k));
                }
                PropKey::Number(n) => {
                    let k = self.interner.intern(&crate::value::format_js_number(*n));
                    self.cur_mut().proto.emit(Op::DefineDataProp(k));
                }
                PropKey::Computed(e) => {
                    let val_slot = self.cur_mut().alloc_temp_slot();
                    self.cur_mut().proto.emit(Op::SetLocal(val_slot));
                    self.cur_mut().proto.emit(Op::Pop);
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::GetLocal(val_slot));
                    self.cur_mut().proto.emit(Op::DefineComputedProp);
                }
            }
            self.cur_mut().proto.emit(Op::Pop);
        }

        Ok(())
    }

    fn compile_expr_named(
        &mut self,
        expr: &Expr,
        inferred_name: Option<&str>,
    ) -> Result<(), CompileError> {
        match expr {
            Expr::Function(f) => self.compile_function_expr_named(f, inferred_name),
            Expr::Class(c) => self.compile_class_expr_named(c, inferred_name),
            _ => self.compile_expr(expr),
        }
    }

    fn compile_expr(&mut self, expr: &Expr) -> Result<(), CompileError> {
        match expr {
            Expr::Undefined => {
                self.cur_mut().proto.emit(Op::Undefined);
            }
            Expr::Null => {
                self.cur_mut().proto.emit(Op::Null);
            }
            Expr::Bool(true) => {
                self.cur_mut().proto.emit(Op::True);
            }
            Expr::Bool(false) => {
                self.cur_mut().proto.emit(Op::False);
            }
            Expr::Number(n) => self.emit_number_const(*n),
            Expr::String(s) => self.emit_string_const(s)?,
            Expr::RegExp { pattern, flags } => {
                let pk = self.interner.intern(pattern);
                let fk = self.interner.intern(flags);
                let pi = self.cur_mut().proto.add_const(JsValue::from_key_id(pk));
                let fi = self.cur_mut().proto.add_const(JsValue::from_key_id(fk));
                self.cur_mut().proto.emit(Op::NewRegExp(pi, fi));
            }
            Expr::Template { quasis, exprs } => {
                self.emit_string_const(&quasis[0])?;
                for (i, e) in exprs.iter().enumerate() {
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::Add);
                    if let Some(q) = quasis.get(i + 1) {
                        if !q.is_empty() {
                            self.emit_string_const(q)?;
                            self.cur_mut().proto.emit(Op::Add);
                        }
                    }
                }
            }
            Expr::This => {
                self.cur_mut().proto.emit(Op::GetThis);
            }
            Expr::SuperProp(prop) => {
                let key = self.interner.intern(prop);
                self.cur_mut().proto.emit(Op::GetSuperProp(key));
            }
            Expr::Ident(name) => {
                if name == "arguments" && !self.cur().is_script && !self.cur().proto.is_arrow {
                    let key = self.interner.intern(name);
                    if self.cur().resolve_local(key).is_none() {
                        self.cur_mut().proto.emit(Op::GetArguments);
                        return Ok(());
                    }
                }
                let key = self.interner.intern(name);
                match self.resolve_var(key) {
                    VarRef::Local(slot) => {
                        self.cur_mut().proto.emit(Op::GetLocal(slot));
                    }
                    VarRef::Upvalue(uv) => {
                        self.cur_mut().proto.emit(Op::GetUpvalue(uv));
                    }
                    VarRef::Global(k) => {
                        if let Some((dep_slot_key, imported_key)) =
                            self.module_imports.get(&k).copied()
                        {
                            match self.resolve_var(dep_slot_key) {
                                VarRef::Local(slot) => {
                                    self.cur_mut().proto.emit(Op::GetLocal(slot));
                                }
                                VarRef::Upvalue(uv) => {
                                    self.cur_mut().proto.emit(Op::GetUpvalue(uv));
                                }
                                VarRef::Global(gk) => {
                                    self.cur_mut().proto.emit(Op::GetGlobal(gk));
                                }
                            }
                            let ic = self.cur_mut().proto.alloc_ic();
                            self.cur_mut().proto.emit(Op::GetProp {
                                key: imported_key,
                                ic,
                            });
                        } else {
                            self.cur_mut().proto.emit(Op::GetGlobal(k));
                        }
                    }
                }
            }
            Expr::Array(elems) => {
                let has_spread = elems.iter().any(|e| matches!(e, ArrayElement::Spread(_)));
                if !has_spread {
                    for el in elems {
                        match el {
                            ArrayElement::Hole => {
                                self.cur_mut().proto.emit(Op::Undefined);
                            }
                            ArrayElement::Expr(e) => self.compile_expr(e)?,
                            ArrayElement::Spread(_) => unreachable!(),
                        }
                    }
                    self.cur_mut().proto.emit(Op::NewArray(elems.len() as u16));
                } else {
                    self.cur_mut().proto.emit(Op::NewArray(0));
                    for el in elems {
                        match el {
                            ArrayElement::Hole => {
                                self.cur_mut().proto.emit(Op::Undefined);
                                self.cur_mut().proto.emit(Op::ArrayPush);
                            }
                            ArrayElement::Expr(e) => {
                                self.compile_expr(e)?;
                                self.cur_mut().proto.emit(Op::ArrayPush);
                            }
                            ArrayElement::Spread(e) => {
                                self.compile_expr(e)?;
                                self.cur_mut().proto.emit(Op::ArraySpread);
                            }
                        }
                    }
                }
            }
            Expr::Object(props) => {
                self.cur_mut().proto.emit(Op::NewObject);
                for p in props {
                    match p {
                        ObjProp::Property { key, value } => match key {
                            PropKey::Ident(s) | PropKey::String(s) => {
                                let k = self.interner.intern(s);
                                self.compile_expr_named(value, Some(s))?;
                                self.cur_mut().proto.emit(Op::DefineDataProp(k));
                            }
                            PropKey::Number(n) => {
                                let ns = crate::value::format_js_number(*n);
                                let k = self.interner.intern(&ns);
                                self.compile_expr_named(value, Some(&ns))?;
                                self.cur_mut().proto.emit(Op::DefineDataProp(k));
                            }
                            PropKey::Computed(ke) => {
                                self.compile_expr(ke)?;
                                self.compile_expr(value)?;
                                self.cur_mut().proto.emit(Op::DefineComputedProp);
                            }
                        },
                        ObjProp::Getter { key, func } => match key {
                            PropKey::Ident(s) | PropKey::String(s) => {
                                let k = self.interner.intern(s);
                                let gname = format!("get {s}");
                                self.compile_function_expr_named(func, Some(&gname))?;
                                self.cur_mut().proto.emit(Op::DefineAccessorProp {
                                    key: k,
                                    is_getter: true,
                                    enumerable: true,
                                });
                            }
                            PropKey::Number(n) => {
                                let ns = crate::value::format_js_number(*n);
                                let k = self.interner.intern(&ns);
                                let gname = format!("get {ns}");
                                self.compile_function_expr_named(func, Some(&gname))?;
                                self.cur_mut().proto.emit(Op::DefineAccessorProp {
                                    key: k,
                                    is_getter: true,
                                    enumerable: true,
                                });
                            }
                            PropKey::Computed(ke) => {
                                self.compile_expr(ke)?;
                                self.compile_function_expr(func)?;
                                self.cur_mut().proto.emit(Op::DefineComputedAccessor {
                                    is_getter: true,
                                    enumerable: true,
                                });
                            }
                        },
                        ObjProp::Setter { key, func } => match key {
                            PropKey::Ident(s) | PropKey::String(s) => {
                                let k = self.interner.intern(s);
                                let sname = format!("set {s}");
                                self.compile_function_expr_named(func, Some(&sname))?;
                                self.cur_mut().proto.emit(Op::DefineAccessorProp {
                                    key: k,
                                    is_getter: false,
                                    enumerable: true,
                                });
                            }
                            PropKey::Number(n) => {
                                let ns = crate::value::format_js_number(*n);
                                let k = self.interner.intern(&ns);
                                let sname = format!("set {ns}");
                                self.compile_function_expr_named(func, Some(&sname))?;
                                self.cur_mut().proto.emit(Op::DefineAccessorProp {
                                    key: k,
                                    is_getter: false,
                                    enumerable: true,
                                });
                            }
                            PropKey::Computed(ke) => {
                                self.compile_expr(ke)?;
                                self.compile_function_expr(func)?;
                                self.cur_mut().proto.emit(Op::DefineComputedAccessor {
                                    is_getter: false,
                                    enumerable: true,
                                });
                            }
                        },
                        ObjProp::Spread(e) => {
                            self.compile_expr(e)?;
                            self.cur_mut().proto.emit(Op::ObjectSpread);
                        }
                    }
                }
            }
            Expr::Function(f) => self.compile_function_expr(f)?,
            Expr::Class(c) => self.compile_class_expr(c)?,
            Expr::Unary { op, arg } => match op {
                UnaryOp::Typeof => {
                    if let Expr::Ident(name) = arg.as_ref() {
                        let key = self.interner.intern(name);
                        match self.resolve_var(key) {
                            VarRef::Local(slot) => {
                                self.cur_mut().proto.emit(Op::GetLocal(slot));
                            }
                            VarRef::Upvalue(uv) => {
                                self.cur_mut().proto.emit(Op::GetUpvalue(uv));
                            }
                            VarRef::Global(k) => {
                                if let Some((dep_slot_key, imported_key)) =
                                    self.module_imports.get(&k).copied()
                                {
                                    match self.resolve_var(dep_slot_key) {
                                        VarRef::Local(slot) => {
                                            self.cur_mut().proto.emit(Op::GetLocal(slot));
                                        }
                                        VarRef::Upvalue(uv) => {
                                            self.cur_mut().proto.emit(Op::GetUpvalue(uv));
                                        }
                                        VarRef::Global(gk) => {
                                            self.cur_mut().proto.emit(Op::GetGlobal(gk));
                                        }
                                    }
                                    let ic = self.cur_mut().proto.alloc_ic();
                                    self.cur_mut().proto.emit(Op::GetProp {
                                        key: imported_key,
                                        ic,
                                    });
                                } else {
                                    self.cur_mut().proto.emit(Op::GetGlobalTypeof(k));
                                }
                            }
                        }
                    } else {
                        self.compile_expr(arg)?;
                    }
                    self.cur_mut().proto.emit(Op::Typeof);
                }
                UnaryOp::Delete => match arg.as_ref() {
                    Expr::Member {
                        object, property, ..
                    } => {
                        self.compile_expr(object)?;
                        let key = self.interner.intern(property);
                        self.cur_mut().proto.emit(Op::DeleteProp(key));
                    }
                    Expr::ComputedMember { object, index, .. } => {
                        self.compile_expr(object)?;
                        self.compile_expr(index)?;
                        self.cur_mut().proto.emit(Op::DeleteElem);
                    }
                    _ => {
                        self.compile_expr(arg)?;
                        self.cur_mut().proto.emit(Op::Pop);
                        self.cur_mut().proto.emit(Op::True);
                    }
                },
                _ => {
                    self.compile_expr(arg)?;
                    let op_code = match op {
                        UnaryOp::Neg => Op::Neg,
                        UnaryOp::Pos => Op::Pos,
                        UnaryOp::Not => Op::Not,
                        UnaryOp::BitNot => Op::BitNot,
                        UnaryOp::Void => Op::Void,
                        UnaryOp::Typeof | UnaryOp::Delete => unreachable!(),
                    };
                    self.cur_mut().proto.emit(op_code);
                }
            },
            Expr::Update { op, prefix, arg } => self.compile_update(*op, *prefix, arg)?,
            Expr::Binary { op, left, right } => {
                self.compile_expr(left)?;
                self.compile_expr(right)?;
                let op_code = match op {
                    BinOp::Add => Op::Add,
                    BinOp::Sub => Op::Sub,
                    BinOp::Mul => Op::Mul,
                    BinOp::Div => Op::Div,
                    BinOp::Rem => Op::Rem,
                    BinOp::Pow => Op::Pow,
                    BinOp::Eq => Op::Eq,
                    BinOp::Neq => Op::Neq,
                    BinOp::StrictEq => Op::StrictEq,
                    BinOp::StrictNeq => Op::StrictNeq,
                    BinOp::Lt => Op::Lt,
                    BinOp::Lte => Op::Lte,
                    BinOp::Gt => Op::Gt,
                    BinOp::Gte => Op::Gte,
                    BinOp::BitAnd => Op::BitAnd,
                    BinOp::BitOr => Op::BitOr,
                    BinOp::BitXor => Op::BitXor,
                    BinOp::Shl => Op::Shl,
                    BinOp::Shr => Op::Shr,
                    BinOp::Ushr => Op::Ushr,
                    BinOp::In => Op::In,
                    BinOp::InstanceOf => Op::InstanceOf,
                };
                self.cur_mut().proto.emit(op_code);
            }
            Expr::Logical { op, left, right } => {
                self.compile_expr(left)?;
                if matches!(op, LogicalOp::Nullish) {
                    let is_nullish = self.cur_mut().emit_jump(Op::JumpIfNullish(0));
                    let end = self.cur_mut().emit_jump(Op::Jump(0));
                    self.cur_mut().patch_jump(is_nullish);
                    self.cur_mut().proto.emit(Op::Pop);
                    self.compile_expr(right)?;
                    self.cur_mut().patch_jump(end);
                    return Ok(());
                }
                self.cur_mut().proto.emit(Op::Dup);
                let skip = match op {
                    LogicalOp::And => self.cur_mut().emit_jump(Op::JumpIfFalse(0)),
                    LogicalOp::Or => self.cur_mut().emit_jump(Op::JumpIfTrue(0)),
                    LogicalOp::Nullish => unreachable!(),
                };
                self.cur_mut().proto.emit(Op::Pop);
                self.compile_expr(right)?;
                self.cur_mut().patch_jump(skip);
            }
            Expr::Conditional {
                test,
                consequent,
                alternate,
            } => {
                self.compile_expr(test)?;
                let else_jump = self.cur_mut().emit_jump(Op::JumpIfFalse(0));
                self.compile_expr(consequent)?;
                let end_jump = self.cur_mut().emit_jump(Op::Jump(0));
                self.cur_mut().patch_jump(else_jump);
                self.compile_expr(alternate)?;
                self.cur_mut().patch_jump(end_jump);
            }
            Expr::Assign { op, left, right } => self.compile_assign(*op, left, right)?,
            Expr::Sequence(list) => {
                for (i, e) in list.iter().enumerate() {
                    self.compile_expr(e)?;
                    if i + 1 < list.len() {
                        self.cur_mut().proto.emit(Op::Pop);
                    }
                }
            }
            Expr::Member {
                object,
                property,
                optional,
            } => {
                self.compile_expr(object)?;
                let key = self.interner.intern(property);
                let ic = self.cur_mut().proto.alloc_ic();
                if *optional {
                    let is_nullish = self.cur_mut().emit_jump(Op::JumpIfNullish(0));
                    self.cur_mut().proto.emit(Op::GetProp { key, ic });
                    let end = self.cur_mut().emit_jump(Op::Jump(0));
                    self.cur_mut().patch_jump(is_nullish);
                    self.cur_mut().proto.emit(Op::Pop);
                    self.cur_mut().proto.emit(Op::Undefined);
                    self.cur_mut().patch_jump(end);
                } else {
                    self.cur_mut().proto.emit(Op::GetProp { key, ic });
                }
            }
            Expr::ComputedMember {
                object,
                index,
                optional,
            } => {
                self.compile_expr(object)?;
                if *optional {
                    let is_nullish = self.cur_mut().emit_jump(Op::JumpIfNullish(0));
                    self.compile_expr(index)?;
                    self.cur_mut().proto.emit(Op::GetElem);
                    let end = self.cur_mut().emit_jump(Op::Jump(0));
                    self.cur_mut().patch_jump(is_nullish);
                    self.cur_mut().proto.emit(Op::Pop);
                    self.cur_mut().proto.emit(Op::Undefined);
                    self.cur_mut().patch_jump(end);
                } else {
                    self.compile_expr(index)?;
                    self.cur_mut().proto.emit(Op::GetElem);
                }
            }
            Expr::Call {
                callee,
                args,
                optional,
            } => self.compile_call(callee, args, *optional)?,
            Expr::New { callee, args } => {
                let has_spread = args.iter().any(|a| matches!(a, CallArg::Spread(_)));
                self.compile_expr(callee)?;
                if !has_spread {
                    for a in args {
                        if let CallArg::Expr(e) = a {
                            self.compile_expr(e)?;
                        }
                    }
                    self.cur_mut().proto.emit(Op::Construct(args.len() as u16));
                } else {
                    self.compile_args_array(args)?;
                    self.cur_mut().proto.emit(Op::ConstructSpread);
                }
            }
            Expr::Await(inner) => {
                self.compile_expr(inner)?;
                self.cur_mut().proto.emit(Op::Await);
            }
            Expr::DynamicImport(spec) => {
                self.compile_expr(spec)?;
                self.cur_mut().proto.emit(Op::DynamicImport);
            }
            Expr::ImportMeta => {
                self.cur_mut().proto.emit(Op::ImportMeta);
            }
        }
        Ok(())
    }

    fn compile_args_array(&mut self, args: &[CallArg]) -> Result<(), CompileError> {
        self.cur_mut().proto.emit(Op::NewArray(0));
        for a in args {
            match a {
                CallArg::Expr(e) => {
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::ArrayPush);
                }
                CallArg::Spread(e) => {
                    self.compile_expr(e)?;
                    self.cur_mut().proto.emit(Op::ArraySpread);
                }
            }
        }
        Ok(())
    }

    fn compile_call(
        &mut self,
        callee: &Expr,
        args: &[CallArg],
        optional: bool,
    ) -> Result<(), CompileError> {
        let has_spread = args.iter().any(|a| matches!(a, CallArg::Spread(_)));
        match callee {
            Expr::Member {
                object,
                property,
                optional: opt_mem,
            } => {
                self.compile_expr(object)?;
                let key = self.interner.intern(property);
                let ic = self.cur_mut().proto.alloc_ic();
                if *opt_mem || optional {
                    let is_nullish = self.cur_mut().emit_jump(Op::JumpIfNullish(0));
                    self.cur_mut().proto.emit(Op::Dup);
                    self.cur_mut().proto.emit(Op::GetProp { key, ic });
                    let fn_nullish = if optional {
                        Some(self.cur_mut().emit_jump(Op::JumpIfNullish(0)))
                    } else {
                        None
                    };
                    if !has_spread {
                        for a in args {
                            if let CallArg::Expr(e) = a {
                                self.compile_expr(e)?;
                            }
                        }
                        self.cur_mut().proto.emit(Op::CallMethod(args.len() as u16));
                    } else {
                        self.compile_args_array(args)?;
                        self.cur_mut().proto.emit(Op::CallSpread);
                    }
                    let end = self.cur_mut().emit_jump(Op::Jump(0));
                    if let Some(fn_j) = fn_nullish {
                        self.cur_mut().patch_jump(fn_j);
                        self.cur_mut().proto.emit(Op::Pop); // pop callee
                    }
                    self.cur_mut().patch_jump(is_nullish);
                    self.cur_mut().proto.emit(Op::Pop); // pop receiver
                    self.cur_mut().proto.emit(Op::Undefined);
                    self.cur_mut().patch_jump(end);
                } else {
                    self.cur_mut().proto.emit(Op::Dup);
                    self.cur_mut().proto.emit(Op::GetProp { key, ic });
                    if !has_spread {
                        for a in args {
                            if let CallArg::Expr(e) = a {
                                self.compile_expr(e)?;
                            }
                        }
                        self.cur_mut().proto.emit(Op::CallMethod(args.len() as u16));
                    } else {
                        self.compile_args_array(args)?;
                        self.cur_mut().proto.emit(Op::CallSpread);
                    }
                }
            }
            Expr::ComputedMember { object, index, .. } => {
                self.compile_expr(object)?;
                self.cur_mut().proto.emit(Op::Dup);
                self.compile_expr(index)?;
                self.cur_mut().proto.emit(Op::GetElem);
                if !has_spread {
                    for a in args {
                        if let CallArg::Expr(e) = a {
                            self.compile_expr(e)?;
                        }
                    }
                    self.cur_mut().proto.emit(Op::CallMethod(args.len() as u16));
                } else {
                    self.compile_args_array(args)?;
                    self.cur_mut().proto.emit(Op::CallSpread);
                }
            }
            Expr::SuperProp(prop) => {
                self.cur_mut().proto.emit(Op::GetThis);
                let key = self.interner.intern(prop);
                self.cur_mut().proto.emit(Op::GetSuperProp(key));
                if !has_spread {
                    for a in args {
                        if let CallArg::Expr(e) = a {
                            self.compile_expr(e)?;
                        }
                    }
                    self.cur_mut().proto.emit(Op::CallMethod(args.len() as u16));
                } else {
                    self.compile_args_array(args)?;
                    self.cur_mut().proto.emit(Op::CallSpread);
                }
            }
            _ => {
                if optional {
                    self.compile_expr(callee)?;
                    let is_nullish = self.cur_mut().emit_jump(Op::JumpIfNullish(0));
                    if !has_spread {
                        for a in args {
                            if let CallArg::Expr(e) = a {
                                self.compile_expr(e)?;
                            }
                        }
                        self.cur_mut().proto.emit(Op::Call(args.len() as u16));
                    } else {
                        let fn_slot = self.cur_mut().alloc_temp_slot();
                        self.cur_mut().proto.emit(Op::SetLocal(fn_slot));
                        self.cur_mut().proto.emit(Op::Pop);
                        self.cur_mut().proto.emit(Op::Undefined);
                        self.cur_mut().proto.emit(Op::GetLocal(fn_slot));
                        self.compile_args_array(args)?;
                        self.cur_mut().proto.emit(Op::CallSpread);
                    }
                    let end = self.cur_mut().emit_jump(Op::Jump(0));
                    self.cur_mut().patch_jump(is_nullish);
                    self.cur_mut().proto.emit(Op::Pop);
                    self.cur_mut().proto.emit(Op::Undefined);
                    self.cur_mut().patch_jump(end);
                } else if !has_spread {
                    self.compile_expr(callee)?;
                    for a in args {
                        if let CallArg::Expr(e) = a {
                            self.compile_expr(e)?;
                        }
                    }
                    self.cur_mut().proto.emit(Op::Call(args.len() as u16));
                } else {
                    self.cur_mut().proto.emit(Op::Undefined);
                    self.compile_expr(callee)?;
                    self.compile_args_array(args)?;
                    self.cur_mut().proto.emit(Op::CallSpread);
                }
            }
        }
        Ok(())
    }

    fn compile_assign(&mut self, op: AssignOp, left: &Expr, right: &Expr) -> Result<(), CompileError> {
        let compound_op = match op {
            AssignOp::Assign => None,
            AssignOp::Add => Some(Op::Add),
            AssignOp::Sub => Some(Op::Sub),
            AssignOp::Mul => Some(Op::Mul),
            AssignOp::Div => Some(Op::Div),
            AssignOp::Rem => Some(Op::Rem),
            AssignOp::Pow => Some(Op::Pow),
            AssignOp::Shl => Some(Op::Shl),
            AssignOp::Shr => Some(Op::Shr),
            AssignOp::Ushr => Some(Op::Ushr),
            AssignOp::BitAnd => Some(Op::BitAnd),
            AssignOp::BitOr => Some(Op::BitOr),
            AssignOp::BitXor => Some(Op::BitXor),
            AssignOp::And | AssignOp::Or | AssignOp::Nullish => None,
        };

        // Logical assignments (`&&=`, `||=`, `??=`)
        if matches!(op, AssignOp::And | AssignOp::Or | AssignOp::Nullish) {
            self.compile_expr(left)?;
            if matches!(op, AssignOp::Nullish) {
                let is_n = self.cur_mut().emit_jump(Op::JumpIfNullish(0));
                let end = self.cur_mut().emit_jump(Op::Jump(0));
                self.cur_mut().patch_jump(is_n);
                self.cur_mut().proto.emit(Op::Pop);
                self.compile_assign(AssignOp::Assign, left, right)?;
                self.cur_mut().patch_jump(end);
                return Ok(());
            }
            self.cur_mut().proto.emit(Op::Dup);
            let skip = match op {
                AssignOp::And => self.cur_mut().emit_jump(Op::JumpIfFalse(0)),
                AssignOp::Or => self.cur_mut().emit_jump(Op::JumpIfTrue(0)),
                _ => unreachable!(),
            };
            self.cur_mut().proto.emit(Op::Pop);
            self.compile_assign(AssignOp::Assign, left, right)?;
            self.cur_mut().patch_jump(skip);
            return Ok(());
        }

        match left {
            Expr::Ident(name) => {
                let key = self.interner.intern(name);
                let var = self.resolve_var(key);
                if matches!(var, VarRef::Global(k) if self.module_imports.contains_key(&k)) {
                    let te_k = self.interner.intern("TypeError");
                    self.cur_mut().proto.emit(Op::GetGlobal(te_k));
                    self.emit_string_const("Assignment to constant variable.")?;
                    self.cur_mut().proto.emit(Op::Construct(1));
                    self.cur_mut().proto.emit(Op::Throw);
                    return Ok(());
                }
                if let Some(bin) = compound_op {
                    match var {
                        VarRef::Local(slot) => self.cur_mut().proto.emit(Op::GetLocal(slot)),
                        VarRef::Upvalue(uv) => self.cur_mut().proto.emit(Op::GetUpvalue(uv)),
                        VarRef::Global(k) => self.cur_mut().proto.emit(Op::GetGlobal(k)),
                    };
                    self.compile_expr(right)?;
                    self.cur_mut().proto.emit(bin);
                } else {
                    self.compile_expr(right)?;
                }
                match var {
                    VarRef::Local(slot) => self.cur_mut().proto.emit(Op::SetLocal(slot)),
                    VarRef::Upvalue(uv) => self.cur_mut().proto.emit(Op::SetUpvalue(uv)),
                    VarRef::Global(k) => self.cur_mut().proto.emit(Op::SetGlobal(k)),
                };
            }
            Expr::Member {
                object, property, ..
            } => {
                let key = self.interner.intern(property);
                self.compile_expr(object)?;
                if let Some(bin) = compound_op {
                    self.cur_mut().proto.emit(Op::Dup);
                    let get_ic = self.cur_mut().proto.alloc_ic();
                    self.cur_mut().proto.emit(Op::GetProp { key, ic: get_ic });
                    self.compile_expr(right)?;
                    self.cur_mut().proto.emit(bin);
                } else {
                    self.compile_expr(right)?;
                }
                let set_ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::SetProp { key, ic: set_ic });
            }
            Expr::ComputedMember { object, index, .. } => {
                self.compile_expr(object)?;
                self.compile_expr(index)?;
                if let Some(bin) = compound_op {
                    self.cur_mut().proto.emit(Op::Dup2);
                    self.cur_mut().proto.emit(Op::GetElem);
                    self.compile_expr(right)?;
                    self.cur_mut().proto.emit(bin);
                } else {
                    self.compile_expr(right)?;
                }
                self.cur_mut().proto.emit(Op::SetElem);
            }
            // Destructuring assignment: `[a, b] = [b, a]` or `({x, y} = obj)`
            Expr::Array(elems) if op == AssignOp::Assign => {
                self.compile_expr(right)?;
                let pat = expr_to_assign_pattern(&Expr::Array(elems.clone()))?;
                self.compile_assign_pattern(&pat)?;
            }
            Expr::Object(props) if op == AssignOp::Assign => {
                self.compile_expr(right)?;
                let pat = expr_to_assign_pattern(&Expr::Object(props.clone()))?;
                self.compile_assign_pattern(&pat)?;
            }
            _ => return Err(CompileError("Invalid left-hand side in assignment".into())),
        }
        Ok(())
    }

    fn compile_assign_pattern(&mut self, pattern: &Pattern) -> Result<(), CompileError> {
        match pattern {
            Pattern::Ident(name) => {
                let key = self.interner.intern(name);
                match self.resolve_var(key) {
                    VarRef::Local(slot) => {
                        self.cur_mut().proto.emit(Op::SetLocal(slot));
                    }
                    VarRef::Upvalue(uv) => {
                        self.cur_mut().proto.emit(Op::SetUpvalue(uv));
                    }
                    VarRef::Global(k) => {
                        if self.module_imports.contains_key(&k) {
                            let te_k = self.interner.intern("TypeError");
                            self.cur_mut().proto.emit(Op::GetGlobal(te_k));
                            self.emit_string_const("Assignment to constant variable.")?;
                            self.cur_mut().proto.emit(Op::Construct(1));
                            self.cur_mut().proto.emit(Op::Throw);
                        } else {
                            self.cur_mut().proto.emit(Op::SetGlobal(k));
                        }
                    }
                }
            }
            Pattern::Assign { left, default } => {
                let skip = self.cur_mut().emit_jump(Op::JumpIfNotUndefined(0));
                self.cur_mut().proto.emit(Op::Pop);
                self.compile_expr(default)?;
                self.cur_mut().patch_jump(skip);
                self.compile_assign_pattern(left)?;
            }
            Pattern::Array { elements, rest } => {
                self.cur_mut().proto.emit(Op::Dup);
                self.cur_mut().proto.emit(Op::GetIterator);
                for elem in elements {
                    self.cur_mut().proto.emit(Op::IteratorNext);
                    self.cur_mut().proto.emit(Op::Pop);
                    if let Some(p) = elem {
                        self.compile_assign_pattern(p)?;
                    }
                    self.cur_mut().proto.emit(Op::Pop);
                }
                if let Some(rp) = rest {
                    self.cur_mut().proto.emit(Op::IteratorRest);
                    self.compile_assign_pattern(rp)?;
                    self.cur_mut().proto.emit(Op::Pop);
                } else {
                    self.cur_mut().proto.emit(Op::Pop);
                }
            }
            Pattern::Object { properties, rest } => {
                let mut excl = Vec::new();
                for prop in properties {
                    self.cur_mut().proto.emit(Op::Dup);
                    if let PropKey::Ident(s) | PropKey::String(s) = &prop.key {
                        let k = self.interner.intern(s);
                        excl.push(k);
                        let ic = self.cur_mut().proto.alloc_ic();
                        self.cur_mut().proto.emit(Op::GetProp { key: k, ic });
                    }
                    self.compile_assign_pattern(&prop.value)?;
                    self.cur_mut().proto.emit(Op::Pop);
                }
                if let Some(rp) = rest {
                    self.cur_mut().proto.emit(Op::Dup);
                    for k in &excl {
                        let idx = self.cur_mut().proto.add_const(JsValue::from_key_id(*k));
                        self.cur_mut().proto.emit(Op::Const(idx));
                    }
                    self.cur_mut().proto.emit(Op::ObjectRest(excl.len() as u16));
                    self.compile_assign_pattern(rp)?;
                    self.cur_mut().proto.emit(Op::Pop);
                }
            }
        }
        Ok(())
    }

    fn compile_update(&mut self, op: UpdateOp, prefix: bool, arg: &Expr) -> Result<(), CompileError> {
        let delta_op = match op {
            UpdateOp::Inc => Op::Add,
            UpdateOp::Dec => Op::Sub,
        };
        match arg {
            Expr::Ident(name) => {
                let key = self.interner.intern(name);
                let var = self.resolve_var(key);
                if matches!(var, VarRef::Global(k) if self.module_imports.contains_key(&k)) {
                    let te_k = self.interner.intern("TypeError");
                    self.cur_mut().proto.emit(Op::GetGlobal(te_k));
                    self.emit_string_const("Assignment to constant variable.")?;
                    self.cur_mut().proto.emit(Op::Construct(1));
                    self.cur_mut().proto.emit(Op::Throw);
                    return Ok(());
                }
                match var {
                    VarRef::Local(slot) => self.cur_mut().proto.emit(Op::GetLocal(slot)),
                    VarRef::Upvalue(uv) => self.cur_mut().proto.emit(Op::GetUpvalue(uv)),
                    VarRef::Global(k) => self.cur_mut().proto.emit(Op::GetGlobal(k)),
                };
                self.cur_mut().proto.emit(Op::Pos); // ToNumber
                if !prefix {
                    self.cur_mut().proto.emit(Op::Dup); // save old numeric value underneath
                }
                self.cur_mut().proto.emit(Op::Int(1));
                self.cur_mut().proto.emit(delta_op);
                match var {
                    VarRef::Local(slot) => self.cur_mut().proto.emit(Op::SetLocal(slot)),
                    VarRef::Upvalue(uv) => self.cur_mut().proto.emit(Op::SetUpvalue(uv)),
                    VarRef::Global(k) => self.cur_mut().proto.emit(Op::SetGlobal(k)),
                };
                if !prefix {
                    self.cur_mut().proto.emit(Op::Pop); // return old value
                }
            }
            Expr::Member {
                object, property, ..
            } => {
                let key = self.interner.intern(property);
                self.compile_expr(object)?;
                let obj_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(obj_slot));
                let get_ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::GetProp { key, ic: get_ic });
                self.cur_mut().proto.emit(Op::Pos);
                let old_slot = self.cur_mut().alloc_temp_slot();
                if !prefix {
                    self.cur_mut().proto.emit(Op::SetLocal(old_slot));
                }
                self.cur_mut().proto.emit(Op::Int(1));
                self.cur_mut().proto.emit(delta_op);
                let new_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(new_slot));
                self.cur_mut().proto.emit(Op::Pop);
                self.cur_mut().proto.emit(Op::GetLocal(obj_slot));
                self.cur_mut().proto.emit(Op::GetLocal(new_slot));
                let set_ic = self.cur_mut().proto.alloc_ic();
                self.cur_mut().proto.emit(Op::SetProp { key, ic: set_ic });
                if !prefix {
                    self.cur_mut().proto.emit(Op::Pop);
                    self.cur_mut().proto.emit(Op::GetLocal(old_slot));
                }
            }
            Expr::ComputedMember { object, index, .. } => {
                self.compile_expr(object)?;
                let obj_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(obj_slot));
                self.cur_mut().proto.emit(Op::Pop);
                self.compile_expr(index)?;
                let idx_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::Pop);

                self.cur_mut().proto.emit(Op::GetLocal(obj_slot));
                self.cur_mut().proto.emit(Op::GetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::GetElem);
                self.cur_mut().proto.emit(Op::Pos);
                let old_slot = self.cur_mut().alloc_temp_slot();
                if !prefix {
                    self.cur_mut().proto.emit(Op::SetLocal(old_slot));
                }
                self.cur_mut().proto.emit(Op::Int(1));
                self.cur_mut().proto.emit(delta_op);
                let new_slot = self.cur_mut().alloc_temp_slot();
                self.cur_mut().proto.emit(Op::SetLocal(new_slot));
                self.cur_mut().proto.emit(Op::Pop);

                self.cur_mut().proto.emit(Op::GetLocal(obj_slot));
                self.cur_mut().proto.emit(Op::GetLocal(idx_slot));
                self.cur_mut().proto.emit(Op::GetLocal(new_slot));
                self.cur_mut().proto.emit(Op::SetElem);
                if !prefix {
                    self.cur_mut().proto.emit(Op::Pop);
                    self.cur_mut().proto.emit(Op::GetLocal(old_slot));
                }
            }
            _ => return Err(CompileError("Invalid update expression target".into())),
        }
        Ok(())
    }
}

fn collect_var_names(stmts: &[Stmt], out: &mut Vec<String>) {
    for s in stmts {
        match s {
            Stmt::VarDecl {
                kind: VarKind::Var,
                decls,
            } => {
                for d in decls {
                    collect_pattern_idents(&d.pattern, out);
                }
            }
            Stmt::Block(inner) => collect_var_names(inner, out),
            Stmt::If {
                consequent,
                alternate,
                ..
            } => {
                collect_var_names(&[*consequent.clone()], out);
                if let Some(a) = alternate {
                    collect_var_names(&[*a.clone()], out);
                }
            }
            Stmt::While { body, .. } | Stmt::DoWhile { body, .. } | Stmt::Labeled { body, .. } => {
                collect_var_names(&[*body.clone()], out);
            }
            Stmt::For { init, body, .. } => {
                if let Some(ForInit::Var(VarKind::Var, decls)) = init {
                    for d in decls {
                        collect_pattern_idents(&d.pattern, out);
                    }
                }
                collect_var_names(&[*body.clone()], out);
            }
            Stmt::ForIn { left, body, .. } | Stmt::ForOf { left, body, .. } => {
                if let ForLeft::Var(VarKind::Var, pat) = left {
                    collect_pattern_idents(pat, out);
                }
                collect_var_names(&[*body.clone()], out);
            }
            Stmt::Switch { cases, .. } => {
                for c in cases {
                    collect_var_names(&c.consequent, out);
                }
            }
            Stmt::Try {
                block,
                catch_block,
                finally_block,
                ..
            } => {
                collect_var_names(block, out);
                if let Some(cb) = catch_block {
                    collect_var_names(cb, out);
                }
                if let Some(fb) = finally_block {
                    collect_var_names(fb, out);
                }
            }
            Stmt::ExportDecl(inner) => {
                collect_var_names(&[*inner.clone()], out);
            }
            _ => {}
        }
    }
}

fn collect_pattern_idents(pat: &Pattern, out: &mut Vec<String>) {
    match pat {
        Pattern::Ident(s) => out.push(s.clone()),
        Pattern::Assign { left, .. } => collect_pattern_idents(left, out),
        Pattern::Array { elements, rest } => {
            for e in elements.iter().flatten() {
                collect_pattern_idents(e, out);
            }
            if let Some(r) = rest {
                collect_pattern_idents(r, out);
            }
        }
        Pattern::Object { properties, rest } => {
            for p in properties {
                collect_pattern_idents(&p.value, out);
            }
            if let Some(r) = rest {
                collect_pattern_idents(r, out);
            }
        }
    }
}

fn expr_to_assign_pattern(expr: &Expr) -> Result<Pattern, CompileError> {
    match expr {
        Expr::Ident(s) => Ok(Pattern::Ident(s.clone())),
        Expr::Assign {
            op: AssignOp::Assign,
            left,
            right,
        } => Ok(Pattern::Assign {
            left: Box::new(expr_to_assign_pattern(left)?),
            default: right.clone(),
        }),
        Expr::Array(elems) => {
            let mut out = Vec::new();
            let mut rest = None;
            for el in elems {
                match el {
                    ArrayElement::Hole => out.push(None),
                    ArrayElement::Expr(e) => out.push(Some(expr_to_assign_pattern(e)?)),
                    ArrayElement::Spread(e) => {
                        rest = Some(Box::new(expr_to_assign_pattern(e)?));
                    }
                }
            }
            Ok(Pattern::Array {
                elements: out,
                rest,
            })
        }
        Expr::Object(props) => {
            let mut out = Vec::new();
            let mut rest = None;
            for p in props {
                match p {
                    ObjProp::Property { key, value } => out.push(ObjPatProp {
                        key: key.clone(),
                        value: expr_to_assign_pattern(value)?,
                    }),
                    ObjProp::Spread(e) => {
                        rest = Some(Box::new(expr_to_assign_pattern(e)?));
                    }
                    _ => return Err(CompileError("Invalid object destructuring target".into())),
                }
            }
            Ok(Pattern::Object {
                properties: out,
                rest,
            })
        }
        _ => Err(CompileError("Invalid destructuring assignment target".into())),
    }
}
