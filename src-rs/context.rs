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

use fxhash::FxHashSet;

use crate::{
    file_cache::MakefileCacheManager,
    fileutil::GlobCache,
    func::CommandResult,
    symtab::{Symbol, Symtab},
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
}
