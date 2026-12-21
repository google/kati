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

use std::{borrow::Cow, num::NonZeroUsize, vec};

use crate::{
    error,
    var::{Var, VarOrigin, Variable},
};
use anyhow::Result;
use bytes::{BufMut, Bytes, BytesMut};
use fxhash::FxHashMap;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Symbol(NonZeroUsize);

impl Symbol {
    pub fn display<'a>(&self, symtab: &'a Symtab) -> Cow<'a, str> {
        String::from_utf8_lossy(&symtab.symbols[self.0.get()])
    }
}

/// Opaque undo-stack watermark for `context::ScopedGlobalVars`.
pub(crate) struct ScopedVarMark(usize);

pub struct Symtab {
    symbols: Vec<Bytes>,
    symbol_data: Vec<Option<Var>>,
    scoped_var_stack: Vec<(Symbol, Option<Var>)>,
    symtab: FxHashMap<Bytes, Symbol>,
    pub shell_sym: Symbol,
    pub allow_rules_sym: Symbol,
    pub kati_readonly_sym: Symbol,
    pub variables_sym: Symbol,
    pub kati_symbols_sym: Symbol,
    pub makefile_list_sym: Symbol,
    pub posix_sym: Symbol,
}

// This default impl is just because clippy will complain
// if we have a fn new() -> Self without a default.
impl Default for Symtab {
    fn default() -> Self {
        Self::new()
    }
}

impl Symtab {
    pub fn new() -> Self {
        let mut symtab = Self {
            symbols: vec![Bytes::new()],
            symbol_data: vec![],
            scoped_var_stack: vec![],
            symtab: FxHashMap::default(),
            shell_sym: Symbol(NonZeroUsize::new(1).unwrap()),
            allow_rules_sym: Symbol(NonZeroUsize::new(1).unwrap()),
            kati_readonly_sym: Symbol(NonZeroUsize::new(1).unwrap()),
            variables_sym: Symbol(NonZeroUsize::new(1).unwrap()),
            kati_symbols_sym: Symbol(NonZeroUsize::new(1).unwrap()),
            makefile_list_sym: Symbol(NonZeroUsize::new(1).unwrap()),
            posix_sym: Symbol(NonZeroUsize::new(1).unwrap()),
        };
        for i in 1u8..=255 {
            assert!(symtab.symbols.len() == i as usize);
            let name = Bytes::from(vec![i]);
            let sym = Symbol(NonZeroUsize::new(i.into()).unwrap());
            symtab.symbols.push(name.clone());
            symtab.symtab.insert(name, sym);
        }

        symtab.shell_sym = symtab.intern("SHELL");
        symtab.allow_rules_sym = symtab.intern(".KATI_ALLOW_RULES");
        symtab.kati_readonly_sym = symtab.intern(".KATI_READONLY");
        symtab.variables_sym = symtab.intern(".VARIABLES");
        symtab.kati_symbols_sym = symtab.intern(".KATI_SYMBOLS");
        symtab.makefile_list_sym = symtab.intern("MAKEFILE_LIST");
        symtab.posix_sym = symtab.intern(".POSIX");

        let shell_status_sym = symtab.intern(".SHELLSTATUS");
        symtab
            .set_global_var(
                shell_status_sym,
                Variable::new_shell_status_var(),
                false,
                None,
            )
            .unwrap();
        let variables_sym = symtab.variables_sym;
        symtab
            .set_global_var(
                variables_sym,
                Variable::new_variable_names(b".VARIABLES", true),
                false,
                None,
            )
            .unwrap();
        let symbols_sym = symtab.kati_symbols_sym;
        symtab
            .set_global_var(
                symbols_sym,
                Variable::new_variable_names(b".KATI_SYMBOLS", false),
                false,
                None,
            )
            .unwrap();

        symtab
    }

    pub fn intern<T: Into<Bytes> + AsRef<[u8]>>(&mut self, s: T) -> Symbol {
        if let [c] = s.as_ref() {
            return Symbol(NonZeroUsize::new(*c as usize).unwrap());
        }
        let s = s.into();
        if let Some(sym) = self.symtab.get(&s) {
            return *sym;
        }
        let sym = Symbol(NonZeroUsize::new(self.symbols.len()).unwrap());
        self.symbols.push(s.clone());
        self.symtab.insert(s, sym);
        sym
    }

    pub fn as_bytes(&self, sym: Symbol) -> Bytes {
        self.symbols[sym.0.get()].clone()
    }

    pub fn peek_global_var(&self, sym: Symbol) -> Option<Var> {
        self.symbol_data.get(sym.0.get())?.clone()
    }

    pub fn get_global_var(
        &self,
        sym: Symbol,
        used_env_vars: &mut fxhash::FxHashSet<Symbol>,
    ) -> Option<Var> {
        let v = self.symbol_data.get(sym.0.get())?.clone()?;
        match v.read().origin() {
            VarOrigin::Environment | VarOrigin::EnvironmentOverride => {
                used_env_vars.insert(sym);
            }
            _ => {}
        }
        Some(v)
    }

    pub fn set_global_var(
        &mut self,
        sym: Symbol,
        var: Var,
        is_override: bool,
        readonly: Option<&mut bool>,
    ) -> Result<()> {
        let idx = sym.0.get();
        if idx >= self.symbol_data.len() {
            self.symbol_data.resize(idx + 1, None);
        }
        let entry = self.symbol_data.get_mut(idx).unwrap();
        if let Some(orig) = entry {
            if orig.read().readonly {
                if let Some(readonly) = readonly {
                    *readonly = true;
                } else {
                    error!(
                        "*** cannot assign to readonly variable: {}",
                        sym.display(self)
                    );
                }
                return Ok(());
            } else if let Some(readonly) = readonly {
                *readonly = false;
            }
            let origin = orig.read().origin();
            if !is_override
                && (origin == VarOrigin::Override || origin == VarOrigin::EnvironmentOverride)
            {
                return Ok(());
            }
            if origin == VarOrigin::CommandLine && var.read().origin() == VarOrigin::File {
                return Ok(());
            }
            if origin == VarOrigin::Automatic {
                error!("overriding automatic variable is not implemented yet");
            }
        }
        *entry = Some(var);
        Ok(())
    }

    pub fn join_symbols(&self, symbols: &[Symbol], sep: &[u8]) -> Bytes {
        let mut r = BytesMut::new();
        let mut first = true;
        for s in symbols {
            if !first {
                r.put_slice(sep);
            } else {
                first = false;
            }
            r.put_slice(&self.as_bytes(*s));
        }
        r.freeze()
    }

    pub fn get_symbol_names<T: Fn(Var) -> bool>(&self, filter: T) -> Vec<(Symbol, Bytes)> {
        self.symbols
            .iter()
            .enumerate()
            .filter_map(|(idx, str)| {
                let var = self.symbol_data.get(idx)?.clone()?;
                if !filter(var) {
                    return None;
                }
                Some((Symbol(NonZeroUsize::new(idx).unwrap()), str.clone()))
            })
            .collect::<Vec<_>>()
    }

    pub fn symbol_count(&self) -> usize {
        self.symbols.len()
    }

    // Internal undo-stack helpers for `context::ScopedGlobalVars`.
    #[cfg(test)]
    pub(crate) fn scoped_var_stack_len(&self) -> usize {
        self.scoped_var_stack.len()
    }

    pub(crate) fn mark_scoped_vars(&self) -> ScopedVarMark {
        ScopedVarMark(self.scoped_var_stack.len())
    }

    pub(crate) fn push_scoped_var(&mut self, sym: Symbol, var: Var) {
        let idx = sym.0.get();
        if idx >= self.symbol_data.len() {
            self.symbol_data.resize(idx + 1, None);
        }
        let orig = self.symbol_data[idx].replace(var);
        self.scoped_var_stack.push((sym, orig));
    }

    pub(crate) fn pop_scoped_vars(&mut self, mark: &ScopedVarMark) {
        debug_assert!(self.scoped_var_stack.len() >= mark.0);
        while self.scoped_var_stack.len() > mark.0 {
            let (sym, orig) = self.scoped_var_stack.pop().unwrap();
            self.symbol_data[sym.0.get()] = orig;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_intern() {
        let mut symtab = Symtab::new();
        let sym = symtab.intern("foo");
        let sym2 = symtab.intern("bar");
        let sym3 = symtab.intern("foo");
        assert_ne!(sym, sym2);
        assert_eq!(sym, sym3);
    }

    #[test]
    fn test_symbol_to_string() {
        let mut symtab = Symtab::new();
        let sym = symtab.intern("foo");
        assert_eq!(sym.display(&symtab), "foo");
    }

    #[test]
    fn test_single_letter_symbol() {
        let mut symtab = Symtab::new();
        let sym = symtab.intern("a");
        assert_eq!(sym.0.get(), 'a' as usize);
    }
}
