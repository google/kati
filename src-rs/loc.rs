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

use bytes::Bytes;

use crate::symtab::{Symbol, Symtab};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Loc {
    pub filename: Option<Symbol>,
    pub line: i32,
}

impl Loc {
    pub fn display(&self, symtab: &Symtab) -> String {
        match self.filename {
            Some(sym) => format!("{}:{}", sym.display(symtab), self.line),
            None => format!("<unknown>:{}", self.line),
        }
    }

    pub fn filename_bytes(&self, symtab: &Symtab) -> Bytes {
        match self.filename {
            Some(sym) => symtab.as_bytes(sym),
            None => Bytes::from_static(b"<unknown>"),
        }
    }
}
