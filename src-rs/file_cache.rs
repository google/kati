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

use std::{
    ffi::{OsStr, OsString},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use fxhash::FxHashMap;

use crate::{context::Context, file::Makefile};

#[derive(Default)]
pub struct MakefileCacheManager {
    cache: FxHashMap<OsString, Option<Arc<Makefile>>>,
    extra_file_deps: FxHashMap<OsString, SystemTime>,
}

pub fn get_makefile(filename: &OsStr, ctx: &mut Context) -> Result<Option<Arc<Makefile>>> {
    if let Some(mk) = ctx.makefile_cache.cache.get(filename) {
        return Ok(mk.clone());
    }
    let filename = filename.to_os_string();
    let mk = Makefile::from_file(&filename, ctx)?;
    ctx.makefile_cache.cache.insert(filename, mk.clone());
    Ok(mk)
}

pub fn add_extra_file_dep(filename: OsString, ctx: &mut Context) {
    let mtime = std::fs::metadata(&filename)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);
    ctx.makefile_cache.extra_file_deps.insert(filename, mtime);
}

pub fn get_all_filenames(ctx: &Context) -> FxHashMap<OsString, SystemTime> {
    let manager = &ctx.makefile_cache;
    let mut ret = FxHashMap::default();
    for (p, mk) in &manager.cache {
        let mtime = mk
            .as_ref()
            .map(|m| m.mtime)
            .or_else(|| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .unwrap_or(UNIX_EPOCH);
        ret.insert(p.clone(), mtime);
    }
    for (f, mtime) in &manager.extra_file_deps {
        ret.insert(f.clone(), *mtime);
    }
    ret
}
