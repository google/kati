/*
Copyright 2025 Google LLC

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

     https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use std::ops::{Deref, DerefMut};

use fxhash::FxHashSet;

use crate::{
    file_cache::MakefileCacheManager,
    fileutil::GlobCache,
    func::CommandResult,
    symtab::{ScopedVarMark, Symbol, Symtab},
    var::Var,
};

// Context holds what are essentially global variables in one
// easily-passed-around struct, to avoid locks that would be
// necessary for true rust global variables.
pub struct Context {
    pub symtab: Symtab,
    pub glob_cache: GlobCache,
    pub command_results: Vec<CommandResult>,
    pub used_undefined_vars: FxHashSet<Symbol>,
    pub used_env_vars: FxHashSet<Symbol>,
    pub makefile_cache: MakefileCacheManager,
    pub shell_status: Option<i32>,
}

// This default impl is just because clippy will complain
// if we have a fn new() -> Self without a default.
impl Default for Context {
    fn default() -> Self {
        Self::new()
    }
}

impl Context {
    pub fn new() -> Self {
        Self {
            symtab: Symtab::new(),
            glob_cache: GlobCache::default(),
            command_results: Vec::new(),
            used_undefined_vars: FxHashSet::default(),
            used_env_vars: FxHashSet::default(),
            makefile_cache: MakefileCacheManager::default(),
            shell_status: None,
        }
    }

    /// Begins a scope that restores any global variables overridden via
    /// [`ScopedGlobalVars::set`] when the returned guard drops.
    pub fn scoped_global_vars(&mut self) -> ScopedGlobalVars<'_> {
        ScopedGlobalVars::new(self)
    }

    /// Begins a scope with an initial global variable override, restoring it
    /// (and any further overrides added via [`ScopedGlobalVars::set`]) on drop.
    pub fn scoped_global_var(&mut self, sym: Symbol, var: Var) -> ScopedGlobalVars<'_> {
        ScopedGlobalVars::with_var(self, sym, var)
    }
}

/// RAII guard that temporarily overrides one or more global variables in `ctx.symtab`
/// and automatically restores their previous values in reverse order when dropped.
///
/// Implements `Deref`/`DerefMut` to `Context` so callers can shadow `ctx` with the
/// guard and continue passing `&mut ctx` into evaluation while the scope is active.
#[must_use = "scoped global variables are restored immediately if the guard is dropped"]
pub struct ScopedGlobalVars<'a> {
    ctx: &'a mut Context,
    mark: ScopedVarMark,
}

impl<'a> ScopedGlobalVars<'a> {
    /// Creates an empty scoped-variable guard borrowing `ctx`.
    pub fn new(ctx: &'a mut Context) -> Self {
        let mark = ctx.symtab.mark_scoped_vars();
        Self { ctx, mark }
    }

    /// Creates a scoped-variable guard borrowing `ctx` with an initial override.
    pub fn with_var(ctx: &'a mut Context, sym: Symbol, var: Var) -> Self {
        let mut scope = Self::new(ctx);
        Self::set(&mut scope, sym, var);
        scope
    }

    /// Temporarily overrides `sym` with `var` until `guard` is dropped.
    ///
    /// Defined as an associated function (rather than a method) to avoid shadowing
    /// methods on the `Deref` target `Context` and to make scoped mutations explicit
    /// when callers shadow `ctx` with the guard.
    pub fn set(guard: &mut Self, sym: Symbol, var: Var) {
        guard.ctx.symtab.push_scoped_var(sym, var);
    }
}

impl Deref for ScopedGlobalVars<'_> {
    type Target = Context;

    fn deref(&self) -> &Context {
        self.ctx
    }
}

impl DerefMut for ScopedGlobalVars<'_> {
    fn deref_mut(&mut self) -> &mut Context {
        self.ctx
    }
}

impl Drop for ScopedGlobalVars<'_> {
    fn drop(&mut self) {
        self.ctx.symtab.pop_scoped_vars(&self.mark);
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    use bytes::Bytes;

    use super::*;
    use crate::var::{VarOrigin, Variable};

    fn simple_var(val: &'static [u8]) -> Var {
        Variable::with_simple_string(Bytes::from_static(val), VarOrigin::Automatic, None, None)
    }

    #[test]
    fn test_scoped_global_vars_single_and_unset() {
        let mut ctx = Context::new();
        let existing = ctx.symtab.intern("EXISTING");
        let unset = ctx.symtab.intern("UNSET");
        let orig = simple_var(b"orig");
        ctx.symtab
            .set_global_var(existing, orig.clone(), false, None)
            .unwrap();

        {
            let override_var = simple_var(b"override");
            let mut ctx = ctx.scoped_global_var(existing, override_var.clone());
            assert!(Arc::ptr_eq(
                &ctx.symtab.peek_global_var(existing).unwrap(),
                &override_var
            ));

            let temp_var = simple_var(b"temp");
            ScopedGlobalVars::set(&mut ctx, unset, temp_var.clone());
            assert!(Arc::ptr_eq(
                &ctx.symtab.peek_global_var(unset).unwrap(),
                &temp_var
            ));
        }

        assert!(Arc::ptr_eq(
            &ctx.symtab.peek_global_var(existing).unwrap(),
            &orig
        ));
        assert!(ctx.symtab.peek_global_var(unset).is_none());
        assert_eq!(ctx.symtab.scoped_var_stack_len(), 0);
    }

    #[test]
    fn test_scoped_global_vars_nested_and_duplicate() {
        let mut ctx = Context::new();
        let sym = ctx.symtab.intern("X");
        let v0 = simple_var(b"0");
        let v1 = simple_var(b"1");
        let v2 = simple_var(b"2");
        let v3 = simple_var(b"3");
        ctx.symtab
            .set_global_var(sym, v0.clone(), false, None)
            .unwrap();

        {
            let mut outer = ctx.scoped_global_vars();
            ScopedGlobalVars::set(&mut outer, sym, v1.clone());
            ScopedGlobalVars::set(&mut outer, sym, v2.clone());
            assert!(Arc::ptr_eq(
                &outer.symtab.peek_global_var(sym).unwrap(),
                &v2
            ));

            {
                let inner = outer.scoped_global_var(sym, v3.clone());
                assert!(Arc::ptr_eq(
                    &inner.symtab.peek_global_var(sym).unwrap(),
                    &v3
                ));
            }

            assert!(Arc::ptr_eq(
                &outer.symtab.peek_global_var(sym).unwrap(),
                &v2
            ));
        }

        assert!(Arc::ptr_eq(&ctx.symtab.peek_global_var(sym).unwrap(), &v0));
        assert_eq!(ctx.symtab.scoped_var_stack_len(), 0);
    }

    #[test]
    fn test_scoped_global_vars_restores_on_error_and_panic() {
        fn intern_and_fail(ctx: &mut Context) -> anyhow::Result<()> {
            let _ = ctx.symtab.intern("TOUCHED_DURING_SCOPE");
            anyhow::bail!("boom");
        }

        let mut ctx = Context::new();
        let sym = ctx.symtab.intern("X");
        let orig = simple_var(b"orig");
        ctx.symtab
            .set_global_var(sym, orig.clone(), false, None)
            .unwrap();

        let err_res: anyhow::Result<()> = (|| {
            let mut ctx = ctx.scoped_global_var(sym, simple_var(b"err"));
            assert!(!Arc::ptr_eq(
                &ctx.symtab.peek_global_var(sym).unwrap(),
                &orig
            ));
            intern_and_fail(&mut ctx)?;
            Ok(())
        })();
        assert!(err_res.is_err());
        assert!(Arc::ptr_eq(
            &ctx.symtab.peek_global_var(sym).unwrap(),
            &orig
        ));
        assert_eq!(ctx.symtab.scoped_var_stack_len(), 0);

        let panic_res = catch_unwind(AssertUnwindSafe(|| {
            let _ctx = ctx.scoped_global_var(sym, simple_var(b"panic"));
            panic!("unwind");
        }));
        assert!(panic_res.is_err());
        assert!(Arc::ptr_eq(
            &ctx.symtab.peek_global_var(sym).unwrap(),
            &orig
        ));
        assert_eq!(ctx.symtab.scoped_var_stack_len(), 0);
    }
}
