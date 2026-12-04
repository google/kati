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

use anyhow::Result;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use fxhash::{FxHashMap, FxHashSet};
use memchr::memchr;
use parking_lot::Mutex;
use std::{ffi::OsStr, os::unix::ffi::OsStrExt, sync::Arc};

use crate::{
    context::Context,
    error, error_loc,
    eval::{Evaluator, FrameType},
    expr::{Evaluable, Value},
    flags::FLAGS,
    loc::Loc,
    log,
    rule::Rule,
    stmt::AssignOp,
    strutil::{Pattern, get_ext, strip_ext, trim_leading_curdir, word_scanner},
    symtab::{Symbol, Symtab},
    timeutil::ScopedTimeReporter,
    var::{ScopedVar, Var, Variable, Vars},
    warn_loc,
};

pub type NamedDepNode = (Symbol, Arc<Mutex<DepNode>>);

#[derive(Debug)]
pub struct DepNode {
    pub output: Symbol,
    pub cmds: Vec<Arc<Value>>,
    pub deps: Vec<NamedDepNode>,
    pub order_onlys: Vec<NamedDepNode>,
    pub validations: Vec<NamedDepNode>,
    pub has_rule: bool,
    pub is_default_target: bool,
    pub is_phony: bool,
    pub is_restat: bool,
    pub is_sandboxed: bool,
    pub implicit_outputs: Vec<Symbol>,
    pub actual_inputs: Vec<Symbol>,
    pub actual_order_only_inputs: Vec<Symbol>,
    pub actual_validations: Vec<Symbol>,
    pub rule_vars: Option<Arc<Vars>>,
    pub depfile_var: Option<Var>,
    pub ninja_pool_var: Option<Var>,
    pub tags_var: Option<Var>,
    pub output_pattern: Option<Symbol>,
    pub loc: Option<Loc>,
}

impl DepNode {
    fn new(
        output: Symbol,
        is_phony: bool,
        is_restat: bool,
        is_sandboxed: bool,
    ) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            output,
            cmds: Vec::new(),
            deps: Vec::new(),
            order_onlys: Vec::new(),
            validations: Vec::new(),
            has_rule: false,
            is_default_target: false,
            is_phony,
            is_restat,
            is_sandboxed,
            implicit_outputs: Vec::new(),
            actual_inputs: Vec::new(),
            actual_order_only_inputs: Vec::new(),
            actual_validations: Vec::new(),
            rule_vars: None,
            depfile_var: None,
            ninja_pool_var: None,
            tags_var: None,
            output_pattern: None,
            loc: None,
        }))
    }
}

fn replace_suffix(s: Symbol, newsuf: &Symbol, symtab: &mut Symtab) -> Symbol {
    let s = symtab.as_bytes(s);
    let s = strip_ext(&s);
    let newsuf = symtab.as_bytes(*newsuf);
    let mut r = BytesMut::with_capacity(s.len() + newsuf.len() + 1);
    r.put_slice(s);
    r.put_u8(b'.');
    r.put_slice(&newsuf);
    symtab.intern(r.freeze())
}

fn apply_output_pattern(
    r: &Rule,
    output: Symbol,
    inputs: &[Symbol],
    symtab: &mut Symtab,
) -> Vec<Symbol> {
    let mut ret = Vec::new();
    if inputs.is_empty() {
        return ret;
    }
    if r.is_suffix_rule {
        for input in inputs {
            ret.push(replace_suffix(output, input, symtab));
        }
        return ret;
    }
    if r.output_patterns.is_empty() {
        ret.extend(inputs);
        return ret;
    }
    assert!(r.output_patterns.len() == 1);
    let pat = Pattern::new(symtab.as_bytes(r.output_patterns[0]));
    for input in inputs {
        let buf = pat.append_subst(&symtab.as_bytes(output), &symtab.as_bytes(*input));
        ret.push(symtab.intern(buf));
    }
    ret
}

struct RuleTrieEntry {
    rule: Arc<Rule>,
    suffix: Vec<u8>,
}

struct RuleTrie {
    rules: Vec<RuleTrieEntry>,
    children: FxHashMap<u8, RuleTrie>,
}

impl RuleTrie {
    fn new() -> Self {
        Self {
            rules: Vec::new(),
            children: FxHashMap::default(),
        }
    }

    fn add(&mut self, name: &[u8], rule: Arc<Rule>) {
        if name.is_empty() || name.starts_with(b"%") {
            self.rules.push(RuleTrieEntry {
                rule,
                suffix: name.to_vec(),
            });
            return;
        }
        let c = name[0];
        self.children
            .entry(c)
            .or_insert_with(RuleTrie::new)
            .add(&name[1..], rule)
    }

    fn get(&self, name: &[u8], out: &mut Vec<Arc<Rule>>) {
        for ent in &self.rules {
            if (ent.suffix.is_empty() && name.is_empty()) || name.ends_with(&ent.suffix[1..]) {
                out.push(ent.rule.clone())
            }
        }
        if name.is_empty() {
            return;
        }
        let c = name[0];
        if let Some(child) = self.children.get(&c) {
            child.get(&name[1..], out);
        }
    }

    fn len(&self) -> usize {
        self.rules.len() + self.children.values().map(|c| c.len()).sum::<usize>()
    }
}

fn is_suffix_rule(output: &Symbol, symtab: &Symtab) -> bool {
    if !is_special_target(output, symtab) {
        return false;
    }
    let mut output = symtab.as_bytes(*output);
    output.advance(1);
    let dot_index = memchr(b'.', &output);
    // If there is only a single dot or the third dot, this is not a
    // suffix rule.
    if let Some(dot_index) = dot_index {
        if memchr(b'.', &output[dot_index + 1..]).is_some() {
            return false;
        }
    } else {
        return false;
    }
    true
}

#[derive(Debug)]
struct RuleMerger {
    rules: Vec<Arc<Rule>>,
    implicit_outputs: Vec<(Symbol, Arc<Mutex<RuleMerger>>)>,
    validations: Vec<Symbol>,
    primary_rule: Option<Arc<Rule>>,
    parent: Option<Arc<Mutex<RuleMerger>>>,
    parent_sym: Option<Symbol>,
    is_double_colon: bool,
}

impl RuleMerger {
    fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            rules: Vec::new(),
            implicit_outputs: Vec::new(),
            validations: Vec::new(),
            primary_rule: None,
            parent: None,
            parent_sym: None,
            is_double_colon: false,
        }))
    }

    fn add_implicit_output(&mut self, output: Symbol, merger: Arc<Mutex<RuleMerger>>) {
        self.implicit_outputs.push((output, merger))
    }

    fn add_validation(&mut self, validation: Symbol) {
        self.validations.push(validation)
    }

    fn set_implicit_output(
        &mut self,
        output: Symbol,
        p: Symbol,
        merger: Arc<Mutex<RuleMerger>>,
        symtab: &Symtab,
    ) -> Result<()> {
        {
            let merger = merger.lock();
            if merger.primary_rule.is_none() {
                error!(
                    "*** implicit output `{}' on phony target `{}'",
                    output.display(symtab),
                    p.display(symtab)
                );
            }
            if let Some(parent) = &self.parent {
                let parent = parent.lock();
                error_loc!(
                    symtab,
                    merger
                        .primary_rule
                        .as_ref()
                        .and_then(|r| r.cmd_loc)
                        .as_ref(),
                    "*** implicit output `{}' of `{}' was already defined by `{}' at {}",
                    output.display(symtab),
                    p.display(symtab),
                    self.parent_sym.unwrap().display(symtab),
                    parent
                        .primary_rule
                        .as_ref()
                        .and_then(|r| r.cmd_loc)
                        .unwrap_or_default()
                        .display(symtab)
                );
            }
            if let Some(primary_rule) = &self.primary_rule {
                error_loc!(
                    symtab,
                    primary_rule.cmd_loc.as_ref(),
                    "*** implicit output `{}' may not have commands",
                    output.display(symtab)
                );
            }
        }
        self.parent = Some(merger);
        self.parent_sym = Some(p);
        Ok(())
    }

    fn add_rule(&mut self, output: Symbol, r: Arc<Rule>, symtab: &Symtab) -> Result<()> {
        if self.rules.is_empty() {
            self.is_double_colon = r.is_double_colon
        } else if self.is_double_colon != r.is_double_colon {
            error_loc!(
                symtab,
                Some(&r.loc),
                "*** target file `{}' has both : and :: entries.",
                output.display(symtab)
            );
        }

        if let Some(primary_rule) = &mut self.primary_rule
            && !r.cmds.is_empty()
            && !is_suffix_rule(&output, symtab)
            && !r.is_double_colon
        {
            if FLAGS.werror_overriding_commands {
                error_loc!(
                    symtab,
                    r.cmd_loc.as_ref(),
                    "*** overriding commands for target `{}', previously defined at {}",
                    output.display(symtab),
                    primary_rule.cmd_loc.unwrap_or_default().display(symtab)
                );
            } else {
                warn_loc!(
                    symtab,
                    r.cmd_loc.as_ref(),
                    "warning: overriding commands for target `{}'",
                    output.display(symtab)
                );
                warn_loc!(
                    symtab,
                    primary_rule.cmd_loc.as_ref(),
                    "warning: ignoring old commands for target `{}'",
                    output.display(symtab)
                )
            }
            *primary_rule = r.clone();
        }
        if self.primary_rule.is_none() && !r.cmds.is_empty() {
            self.primary_rule = Some(r.clone());
        }
        self.rules.push(r);
        Ok(())
    }

    fn fill_dep_node_from_rule(
        &self,
        output: Symbol,
        r: &Rule,
        n: &mut DepNode,
        symtab: &mut Symtab,
    ) {
        if self.is_double_colon {
            n.cmds.extend(r.cmds.iter().cloned());
        }

        n.actual_inputs
            .extend(apply_output_pattern(r, output, &r.inputs, symtab));
        n.actual_order_only_inputs.extend(apply_output_pattern(
            r,
            output,
            &r.order_only_inputs,
            symtab,
        ));

        if !r.output_patterns.is_empty() {
            assert!(r.output_patterns.len() == 1);
            n.output_pattern = Some(r.output_patterns[0]);
        }
    }

    fn fill_dep_node_loc(&self, r: &Rule, n: &mut DepNode) {
        n.loc = Some(r.loc);
        if !r.cmds.is_empty()
            && let Some(cmd_loc) = r.cmd_loc
        {
            n.loc = Some(cmd_loc);
        }
    }

    fn fill_dep_node(
        &self,
        output: Symbol,
        pattern_rule: &Option<Arc<Rule>>,
        n: &Arc<Mutex<DepNode>>,
        symtab: &mut Symtab,
    ) {
        let mut n = n.lock();
        if let Some(primary_rule) = &self.primary_rule {
            assert!(pattern_rule.is_none());
            self.fill_dep_node_from_rule(output, primary_rule, &mut n, symtab);
            self.fill_dep_node_loc(primary_rule, &mut n);
            n.cmds = primary_rule.cmds.clone();
        } else if let Some(pattern_rule) = pattern_rule {
            self.fill_dep_node_from_rule(output, pattern_rule, &mut n, symtab);
            self.fill_dep_node_loc(pattern_rule, &mut n);
            n.cmds = pattern_rule.cmds.clone();
        }

        for r in &self.rules {
            if let Some(primary_rule) = &self.primary_rule
                && Arc::ptr_eq(r, primary_rule)
            {
                continue;
            }
            self.fill_dep_node_from_rule(output, r, &mut n, symtab);
            if n.loc.is_none() {
                n.loc = Some(r.loc)
            }
        }

        for (sym, merger) in &self.implicit_outputs {
            n.implicit_outputs.push(*sym);
            let merger = merger.lock();
            for r in &merger.rules {
                self.fill_dep_node_from_rule(output, r, &mut n, symtab);
            }
        }

        for validation in &self.validations {
            n.actual_validations.push(*validation)
        }
    }
}

type SuffixRuleMap = FxHashMap<Bytes, Vec<Arc<Rule>>>;

struct DepBuilder<'a> {
    ev: &'a mut Evaluator,
    ctx: &'a mut Context,
    rules: FxHashMap<Symbol, Arc<Mutex<RuleMerger>>>,
    rule_vars: FxHashMap<Symbol, Arc<Vars>>,
    cur_rule_vars: Option<Arc<Vars>>,

    implicit_rules: RuleTrie,
    suffix_rules: SuffixRuleMap,

    first_rule: Option<Symbol>,
    done: FxHashMap<Symbol, Arc<Mutex<DepNode>>>,
    phony: FxHashSet<Symbol>,
    restat: FxHashSet<Symbol>,
    sandboxed: FxHashSet<Symbol>,
    depfile_var_name: Symbol,
    implicit_outputs_var_name: Symbol,
    ninja_pool_var_name: Symbol,
    validations_var_name: Symbol,
    tags_var_name: Symbol,
}

#[derive(Debug)]
struct PickedRuleInfo {
    merger: Option<Arc<Mutex<RuleMerger>>>,
    pattern_rule: Option<Arc<Rule>>,
    vars: Option<Arc<Vars>>,
}

impl<'a> DepBuilder<'a> {
    fn new(ev: &'a mut Evaluator, ctx: &'a mut Context) -> Result<Self> {
        let rule_vars = std::mem::take(&mut ev.rule_vars);
        let depfile_var_name = ctx.symtab.intern(".KATI_DEPFILE");
        let implicit_outputs_var_name = ctx.symtab.intern(".KATI_IMPLICIT_OUTPUTS");
        let ninja_pool_var_name = ctx.symtab.intern(".KATI_NINJA_POOL");
        let validations_var_name = ctx.symtab.intern(".KATI_VALIDATIONS");
        let tags_var_name = ctx.symtab.intern(".KATI_TAGS");
        let mut ret = Self {
            ev,
            ctx,
            rules: FxHashMap::default(),
            rule_vars,
            cur_rule_vars: None,

            implicit_rules: RuleTrie::new(),
            suffix_rules: FxHashMap::default(),

            first_rule: None,
            done: FxHashMap::default(),
            phony: FxHashSet::default(),
            restat: FxHashSet::default(),
            sandboxed: FxHashSet::default(),
            depfile_var_name,
            implicit_outputs_var_name,
            ninja_pool_var_name,
            validations_var_name,
            tags_var_name,
        };
        let _tr = ScopedTimeReporter::new("make dep (populate)");
        ret.populate_rules()?;
        if FLAGS.enable_stat_logs {
            eprintln!("*kati*: {} explicit rules", ret.rules.len());
            eprintln!("*kati*: {} implicit rules", ret.implicit_rules.len());
            eprintln!("*kati*: {} suffix rules", ret.suffix_rules.len());
        }

        ret.handle_special_targets();

        Ok(ret)
    }

    fn handle_special_targets(&mut self) {
        let phony_sym = self.ctx.symtab.intern(".PHONY");
        if let Some((targets, _)) = self.get_rule_inputs(phony_sym) {
            for t in targets {
                self.phony.insert(t);
            }
        }
        let restat_sym = self.ctx.symtab.intern(".KATI_RESTAT");
        if let Some((targets, _)) = self.get_rule_inputs(restat_sym) {
            for t in targets {
                self.restat.insert(t);
            }
        }
        let sandboxed_sym = self.ctx.symtab.intern(".KATI_SANDBOXED");
        if let Some((targets, _)) = self.get_rule_inputs(sandboxed_sym) {
            for t in targets {
                self.sandboxed.insert(t);
            }
        }
        let suffixes_sym = self.ctx.symtab.intern(".SUFFIXES");
        if let Some((targets, loc)) = self.get_rule_inputs(suffixes_sym) {
            if targets.is_empty() {
                self.suffix_rules.clear();
            } else {
                warn_loc!(
                    &self.ctx.symtab,
                    Some(&loc),
                    "kati doesn't support .SUFFIXES with prerequisites"
                );
            }
        }

        let unsupported_builtin_targets = vec![
            ".DEFAULT",
            ".PRECIOUS",
            ".INTERMEDIATE",
            ".SECONDARY",
            ".SECONDEXPANSION",
            ".IGNORE",
            ".LOW_RESOLUTION_TIME",
            ".SILENT",
            ".EXPORT_ALL_VARIABLES",
            ".NOTPARALLEL",
            ".ONESHELL",
        ];
        for p in unsupported_builtin_targets {
            let p_sym = self.ctx.symtab.intern(p);
            if let Some((_, loc)) = self.get_rule_inputs(p_sym) {
                warn_loc!(&self.ctx.symtab, Some(&loc), "kati doesn't support {p}");
            }
        }
    }

    fn build(&mut self, mut targets: Vec<Symbol>) -> Result<Vec<NamedDepNode>> {
        let Some(first_rule) = self.first_rule else {
            error!("*** No targets.");
        };

        if !FLAGS.gen_all_targets && targets.is_empty() {
            targets.push(first_rule);
        }
        if FLAGS.gen_all_targets {
            let mut non_root_targets = FxHashSet::default();
            for (sym, merger) in &self.rules {
                if is_special_target(sym, &self.ctx.symtab) {
                    continue;
                }
                for r in merger.lock().rules.iter() {
                    for t in &r.inputs {
                        non_root_targets.insert(*t);
                    }
                    for t in &r.order_only_inputs {
                        non_root_targets.insert(*t);
                    }
                }
            }

            let mut rule_keys = self
                .rules
                .keys()
                .copied()
                .filter(|t| {
                    !non_root_targets.contains(t) && !is_special_target(t, &self.ctx.symtab)
                })
                .collect::<Vec<_>>();
            rule_keys.sort_by_cached_key(|k| self.ctx.symtab.as_bytes(*k));
            targets.extend(rule_keys);
        }

        // TODO: LogStats?

        let mut nodes = Vec::new();
        for target in targets {
            let v = Arc::new(Vars::new());
            self.cur_rule_vars = Some(v.clone());
            self.ev.current_scope = Some(v.clone());
            let n = self.build_plan(target, None)?;
            nodes.push((target, n));
            self.ev.current_scope = None;
            self.cur_rule_vars = None;
        }
        Ok(nodes)
    }

    fn exists(&self, target: Symbol) -> bool {
        self.rules.contains_key(&target)
            || self.phony.contains(&target)
            || std::fs::exists(OsStr::from_bytes(&self.ctx.symtab.as_bytes(target)))
                .is_ok_and(|v| v)
    }

    fn get_rule_inputs(&self, s: Symbol) -> Option<(Vec<Symbol>, Loc)> {
        let merger = self.rules.get(&s)?;
        let merger = merger.lock();
        let mut ret = Vec::new();
        assert!(!merger.rules.is_empty());
        for r in &merger.rules {
            for i in &r.inputs {
                ret.push(*i);
            }
        }

        Some((ret, merger.rules[0].loc))
    }

    fn populate_rules(&mut self) -> Result<()> {
        // TODO: Is this take necessary, or can we refactor how we pass around ev?
        for rule in std::mem::take(&mut self.ev.rules) {
            let rule = Arc::new(rule);
            if rule.outputs.is_empty() {
                self.populate_implicit_rule(rule)?;
            } else {
                self.populate_explicit_rule(rule)?;
            }
        }
        for rules in self.suffix_rules.values_mut() {
            rules.reverse();
        }
        let rule_var_symbols: Vec<(Symbol, Arc<Vars>)> = self
            .rule_vars
            .iter()
            .filter_map(|(&sym, vars)| {
                if self.rules.contains_key(&sym) {
                    Some((sym, vars.clone()))
                } else {
                    None
                }
            })
            .collect();
        for (symbol, vars) in rule_var_symbols {
            let merger = self.rules[&symbol].clone();
            if let Some(var) =
                vars.lookup(self.implicit_outputs_var_name, &mut self.ctx.used_env_vars)
            {
                let implicit_outputs = var.read().eval_to_buf(self.ev, self.ctx)?;

                for output in word_scanner(&implicit_outputs) {
                    let sym = self
                        .ctx
                        .symtab
                        .intern(implicit_outputs.slice_ref(trim_leading_curdir(output)));
                    let target_merger = self
                        .rules
                        .entry(sym)
                        .or_insert_with(RuleMerger::new)
                        .clone();
                    target_merger.lock().set_implicit_output(
                        sym,
                        symbol,
                        merger.clone(),
                        &self.ctx.symtab,
                    )?;
                    merger.lock().add_implicit_output(sym, target_merger);
                }
            }

            if let Some(var) = vars.lookup(self.validations_var_name, &mut self.ctx.used_env_vars) {
                let validations = var.read().eval_to_buf(self.ev, self.ctx)?;

                for validation in word_scanner(&validations) {
                    let sym = self
                        .ctx
                        .symtab
                        .intern(validations.slice_ref(trim_leading_curdir(validation)));
                    merger.lock().add_validation(sym);
                }
            }
        }
        Ok(())
    }

    fn populate_suffix_rule(&mut self, rule: &Rule, output: Symbol) -> Result<bool> {
        if !is_suffix_rule(&output, &self.ctx.symtab) {
            return Ok(false);
        }

        if FLAGS.werror_suffix_rules {
            error_loc!(
                &self.ctx.symtab,
                Some(&rule.loc),
                "*** suffix rules are obsolete: {}",
                output.display(&self.ctx.symtab)
            );
        } else if FLAGS.warn_suffix_rules {
            warn_loc!(
                &self.ctx.symtab,
                Some(&rule.loc),
                "warning: suffix rules are deprecated: {}",
                output.display(&self.ctx.symtab)
            );
        }

        let mut output = self.ctx.symtab.as_bytes(output);
        output.advance(1);
        let dot_index = memchr(b'.', &output).unwrap();

        let input_suffix = output.slice(..dot_index);
        let output_suffix = output.slice(dot_index + 1..);
        let mut r = rule.clone();
        r.inputs.clear();
        r.inputs.push(self.ctx.symtab.intern(input_suffix));
        r.is_suffix_rule = true;
        self.suffix_rules
            .entry(output_suffix)
            .or_default()
            .push(Arc::new(r));
        Ok(true)
    }

    fn populate_explicit_rule(&mut self, rule: Arc<Rule>) -> Result<()> {
        for output in &rule.outputs {
            if self.first_rule.is_none() && !is_special_target(output, &self.ctx.symtab) {
                self.first_rule = Some(*output);
            }
            self.rules
                .entry(*output)
                .or_insert_with(RuleMerger::new)
                .lock()
                .add_rule(*output, rule.clone(), &self.ctx.symtab)?;
            self.populate_suffix_rule(&rule, *output)?;
        }
        Ok(())
    }

    fn is_ignorable_implicit_rule(rule: &Rule, symtab: &Symtab) -> bool {
        // As kati doesn't have RCS/SCCS related default rules, we can
        // safely ignore suppression for them.
        if rule.inputs.len() != 1 {
            return false;
        }
        if !rule.order_only_inputs.is_empty() {
            return false;
        }
        if !rule.cmds.is_empty() {
            return false;
        }
        let i = symtab.as_bytes(rule.inputs[0]);
        let i = i.as_ref();
        i == b"RCS/%,v" || i == b"RCS/%" || i == b"%,v" || i == b"s.%" || i == b"SCCS/s.%"
    }

    fn populate_implicit_rule(&mut self, rule: Arc<Rule>) -> Result<()> {
        for output_pattern in &rule.output_patterns {
            let op = self.ctx.symtab.as_bytes(*output_pattern);
            if op.as_ref() != b"%" || !Self::is_ignorable_implicit_rule(&rule, &self.ctx.symtab) {
                if FLAGS.werror_implicit_rules {
                    error_loc!(
                        &self.ctx.symtab,
                        Some(&rule.loc),
                        "*** implicit rules are obsolete: {}",
                        output_pattern.display(&self.ctx.symtab)
                    );
                } else if FLAGS.warn_implicit_rules {
                    warn_loc!(
                        &self.ctx.symtab,
                        Some(&rule.loc),
                        "warning: implicit rules are deprecated: {}",
                        output_pattern.display(&self.ctx.symtab)
                    );
                }

                self.implicit_rules.add(&op, rule.clone())
            }
        }
        Ok(())
    }

    fn lookup_rule_merger(&self, o: Symbol) -> Option<Arc<Mutex<RuleMerger>>> {
        self.rules.get(&o).cloned()
    }

    fn lookup_rule_vars(&self, o: Symbol) -> Option<Arc<Vars>> {
        self.rule_vars.get(&o).cloned()
    }

    fn can_pick_implicit_rule(
        &mut self,
        rule: &Rule,
        output: Symbol,
        n: Arc<Mutex<DepNode>>,
    ) -> Option<Arc<Rule>> {
        let output_str = self.ctx.symtab.as_bytes(output);
        let mut matched = None;
        for output_pattern in &rule.output_patterns {
            let pat = Pattern::new(self.ctx.symtab.as_bytes(*output_pattern));
            if pat.matches(&output_str) {
                let mut ok = true;
                for input in &rule.inputs {
                    let buf = pat.append_subst(&output_str, &self.ctx.symtab.as_bytes(*input));
                    let sym = self.ctx.symtab.intern(buf);
                    if !self.exists(sym) {
                        ok = false;
                        break;
                    }
                }

                if ok {
                    matched = Some(*output_pattern);
                    break;
                }
            }
        }
        let matched = matched?;

        let mut rule = rule.clone();
        if rule.output_patterns.len() > 1 {
            // We should mark all other output patterns as used.
            let pat = Pattern::new(self.ctx.symtab.as_bytes(matched));
            for output_pattern in &rule.output_patterns {
                if *output_pattern == matched {
                    continue;
                }
                let buf = pat.append_subst(&output_str, &self.ctx.symtab.as_bytes(*output_pattern));
                let sym = self.ctx.symtab.intern(buf);
                self.done.insert(sym, n.clone());
            }
            rule.output_patterns.clear();
            rule.output_patterns.push(matched);
        }
        Some(Arc::new(rule))
    }

    fn merge_implicit_rule_vars(
        &self,
        output: Symbol,
        vars: Option<Arc<Vars>>,
    ) -> Option<Arc<Vars>> {
        let Some(mut found) = self.rule_vars.get(&output).cloned() else {
            return vars;
        };
        let Some(vars) = vars else {
            return Some(found.clone());
        };
        let r = Arc::make_mut(&mut found);
        r.merge_from(&vars);
        Some(found)
    }

    fn pick_rule(&mut self, output: Symbol, n: &Arc<Mutex<DepNode>>) -> Option<PickedRuleInfo> {
        let rule_merger = self.lookup_rule_merger(output);
        let vars = self.lookup_rule_vars(output);
        if let Some(rule_merger) = &rule_merger
            && rule_merger.lock().primary_rule.is_some()
        {
            let mut vars = vars;
            for (sym, _) in &rule_merger.lock().implicit_outputs {
                vars = self.merge_implicit_rule_vars(*sym, vars);
            }
            return Some(PickedRuleInfo {
                merger: Some(rule_merger.clone()),
                pattern_rule: None,
                vars,
            });
        }

        let mut irules = Vec::new();
        self.implicit_rules
            .get(&self.ctx.symtab.as_bytes(output), &mut irules);
        for rule in irules.into_iter().rev() {
            let Some(pattern_rule) = self.can_pick_implicit_rule(&rule, output, n.clone()) else {
                continue;
            };
            if rule_merger.is_some() {
                return Some(PickedRuleInfo {
                    merger: rule_merger,
                    pattern_rule: Some(pattern_rule),
                    vars,
                });
            }
            assert!(pattern_rule.output_patterns.len() == 1);
            let vars = self.merge_implicit_rule_vars(pattern_rule.output_patterns[0], vars);
            return Some(PickedRuleInfo {
                merger: None,
                pattern_rule: Some(pattern_rule),
                vars,
            });
        }

        let output_str = self.ctx.symtab.as_bytes(output);
        let Some(output_suffix) = get_ext(&output_str) else {
            if rule_merger.is_some() {
                return Some(PickedRuleInfo {
                    merger: rule_merger,
                    pattern_rule: None,
                    vars,
                });
            } else {
                return None;
            }
        };
        if !output_suffix.starts_with(b".") {
            if rule_merger.is_some() {
                return Some(PickedRuleInfo {
                    merger: rule_merger,
                    pattern_rule: None,
                    vars,
                });
            } else {
                return None;
            }
        }
        let output_suffix = &output_suffix[1..];

        let Some(found) = self.suffix_rules.get(output_suffix) else {
            if rule_merger.is_some() {
                return Some(PickedRuleInfo {
                    merger: rule_merger,
                    pattern_rule: None,
                    vars,
                });
            } else {
                return None;
            }
        };

        for irule in found {
            assert!(irule.inputs.len() == 1);
            let input = replace_suffix(output, &irule.inputs[0], &mut self.ctx.symtab);
            if !self.exists(input) {
                continue;
            }

            if rule_merger.is_some() {
                return Some(PickedRuleInfo {
                    merger: rule_merger,
                    pattern_rule: Some(irule.clone()),
                    vars,
                });
            }
            let mut vars = vars;
            if vars.is_some() {
                assert!(irule.outputs.len() == 1);
                vars = self.merge_implicit_rule_vars(irule.outputs[0], vars);
            }
            return Some(PickedRuleInfo {
                merger: rule_merger,
                pattern_rule: Some(irule.clone()),
                vars,
            });
        }

        if rule_merger.is_some() {
            Some(PickedRuleInfo {
                merger: rule_merger,
                pattern_rule: None,
                vars,
            })
        } else {
            None
        }
    }

    fn build_plan(
        &mut self,
        mut output: Symbol,
        needed_by: Option<Symbol>,
    ) -> Result<Arc<Mutex<DepNode>>> {
        log!(
            "BuildPlan: {} for {:?}",
            output.display(&self.ctx.symtab),
            needed_by
        );

        if let Some(found) = self.done.get(&output) {
            return Ok(found.clone());
        }

        let n = DepNode::new(
            output,
            self.phony.contains(&output),
            self.restat.contains(&output),
            self.sandboxed.contains(&output),
        );
        self.done.insert(output, n.clone());

        let Some(mut picked_rule_info) = self.pick_rule(output, &n) else {
            return Ok(n);
        };
        if let Some(merger) = &picked_rule_info.merger
            && merger.lock().parent.is_some()
        {
            output = merger.lock().parent_sym.unwrap();
            self.done.insert(output, n.clone());
            n.lock().output = output;
            let Some(new_picked_rule_info) = self.pick_rule(output, &n) else {
                return Ok(n);
            };
            // Update the picked_rule_info with the new values
            picked_rule_info = new_picked_rule_info;
        }
        let output_str = self.ctx.symtab.as_bytes(output);

        if let Some(merger) = &picked_rule_info.merger {
            merger.lock().fill_dep_node(
                output,
                &picked_rule_info.pattern_rule,
                &n,
                &mut self.ctx.symtab,
            );
        } else if picked_rule_info.pattern_rule.is_some() {
            RuleMerger::new().lock().fill_dep_node(
                output,
                &picked_rule_info.pattern_rule,
                &n,
                &mut self.ctx.symtab,
            );
        }

        let mut sv = Vec::new();
        let frame = self.ev.enter(
            FrameType::Dependency,
            output_str.clone(),
            n.lock().loc.unwrap_or_default(),
        );

        if let Some(vars) = &picked_rule_info.vars {
            for (name, var) in vars.0.lock().iter() {
                let mut new_var = var.clone();
                match var.read().assign_op {
                    Some(AssignOp::PlusEq) => {
                        if let Some(old_var) = self.ev.lookup_var(*name, self.ctx)? {
                            let mut s = old_var.read().eval_to_buf_mut(self.ev, self.ctx)?;
                            if !s.is_empty() {
                                s.put_u8(b' ')
                            }
                            new_var.read().eval(self.ev, self.ctx, &mut s)?;
                            new_var = Variable::with_simple_string(
                                s.freeze(),
                                old_var.read().origin(),
                                frame.current(),
                                n.lock().loc,
                            );
                        }
                    }
                    Some(AssignOp::QuestionEq)
                        if self.ev.lookup_var(*name, self.ctx)?.is_some() =>
                    {
                        continue;
                    }
                    _ => {}
                }

                if *name == self.depfile_var_name {
                    n.lock().depfile_var = Some(new_var);
                } else if *name == self.implicit_outputs_var_name
                    || *name == self.validations_var_name
                {
                } else if *name == self.ninja_pool_var_name {
                    n.lock().ninja_pool_var = Some(new_var);
                } else if *name == self.tags_var_name {
                    n.lock().tags_var = Some(new_var);
                } else {
                    sv.push(ScopedVar::new(
                        self.cur_rule_vars.clone().unwrap(),
                        *name,
                        new_var,
                    ));
                }
            }
        }

        if FLAGS.warn_phony_looks_real && n.lock().is_phony && output_str.contains(&b'/') {
            if FLAGS.werror_phony_looks_real {
                error_loc!(
                    &self.ctx.symtab,
                    n.lock().loc.as_ref(),
                    "*** PHONY target \"{}\" looks like a real file (contains a \"/\")",
                    output.display(&self.ctx.symtab)
                );
            } else {
                warn_loc!(
                    &self.ctx.symtab,
                    n.lock().loc.as_ref(),
                    "warning: PHONY target \"{}\" looks like a real file (contains a \"/\")",
                    output.display(&self.ctx.symtab)
                );
            }
        }

        if !FLAGS.writable.is_empty() && !n.lock().is_phony {
            let mut found = false;
            for w in &FLAGS.writable {
                if output_str.starts_with(w.as_bytes()) {
                    found = true;
                    break;
                }
            }
            if !found {
                if FLAGS.werror_writable {
                    error_loc!(
                        &self.ctx.symtab,
                        n.lock().loc.as_ref(),
                        "*** writing to readonly directory: \"{}\"",
                        output.display(&self.ctx.symtab)
                    );
                } else {
                    warn_loc!(
                        &self.ctx.symtab,
                        n.lock().loc.as_ref(),
                        "warning: writing to readonly directory: \"{}\"",
                        output.display(&self.ctx.symtab)
                    );
                }
            }
        }

        let implicit_outputs = n.lock().implicit_outputs.clone();
        for output in implicit_outputs {
            self.done.insert(output, n.clone());

            let output_str = self.ctx.symtab.as_bytes(output);
            if FLAGS.warn_phony_looks_real && n.lock().is_phony && output_str.contains(&b'/') {
                if FLAGS.werror_phony_looks_real {
                    error_loc!(
                        &self.ctx.symtab,
                        n.lock().loc.as_ref(),
                        "*** PHONY target \"{}\" looks like a real file (contains a \"/\")",
                        output.display(&self.ctx.symtab)
                    );
                } else {
                    warn_loc!(
                        &self.ctx.symtab,
                        n.lock().loc.as_ref(),
                        "warning: PHONY target \"{}\" looks like a real file (contains a \"/\")",
                        output.display(&self.ctx.symtab)
                    );
                }
            }

            if !FLAGS.writable.is_empty() && !n.lock().is_phony {
                let mut found = false;
                for w in &FLAGS.writable {
                    if output_str.starts_with(w.as_bytes()) {
                        found = true;
                        break;
                    }
                }
                if !found {
                    if FLAGS.werror_writable {
                        error_loc!(
                            &self.ctx.symtab,
                            n.lock().loc.as_ref(),
                            "*** writing to readonly directory: \"{}\"",
                            output.display(&self.ctx.symtab)
                        );
                    } else {
                        warn_loc!(
                            &self.ctx.symtab,
                            n.lock().loc.as_ref(),
                            "warning: writing to readonly directory: \"{}\"",
                            output.display(&self.ctx.symtab)
                        );
                    }
                }
            }
        }

        let actual_inputs = n.lock().actual_inputs.clone();
        for input in actual_inputs {
            let c = self.build_plan(input, Some(output))?;
            n.lock().deps.push((input, c.clone()));

            let mut is_phony = c.lock().is_phony;
            if !is_phony && !c.lock().has_rule && FLAGS.top_level_phony {
                is_phony = !self.ctx.symtab.as_bytes(input).contains(&b'/');
            }
            if !n.lock().is_phony && is_phony {
                if FLAGS.werror_real_to_phony {
                    error_loc!(
                        &self.ctx.symtab,
                        n.lock().loc.as_ref(),
                        "*** real file \"{}\" depends on PHONY target \"{}\"",
                        output.display(&self.ctx.symtab),
                        input.display(&self.ctx.symtab)
                    );
                } else if FLAGS.warn_real_to_phony {
                    warn_loc!(
                        &self.ctx.symtab,
                        n.lock().loc.as_ref(),
                        "warning: real file \"{}\" depends on PHONY target \"{}\"",
                        output.display(&self.ctx.symtab),
                        input.display(&self.ctx.symtab)
                    );
                }
            }
        }

        let actual_order_only_inputs = n.lock().actual_order_only_inputs.clone();
        for input in actual_order_only_inputs {
            let c = self.build_plan(input, Some(output))?;
            n.lock().order_onlys.push((input, c));
        }

        let actual_validations = n.lock().actual_validations.clone();
        for validation in actual_validations {
            if !FLAGS.use_ninja_validations {
                error_loc!(
                    &self.ctx.symtab,
                    n.lock().loc.as_ref(),
                    ".KATI_VALIDATIONS not allowed without --use_ninja_validations"
                );
            }
            let c = self.build_plan(validation, Some(output))?;
            n.lock().validations.push((validation, c));
        }

        // Block on werror_writable/werror_phony_looks_real, because otherwise we
        // can't rely on is_phony being valid for this check.
        if !n.lock().is_phony
            && n.lock().cmds.is_empty()
            && FLAGS.werror_writable
            && FLAGS.werror_phony_looks_real
        {
            let n = n.lock();
            if n.deps.is_empty() && n.order_onlys.is_empty() {
                if FLAGS.werror_real_no_cmds_or_deps {
                    error_loc!(
                        &self.ctx.symtab,
                        n.loc.as_ref(),
                        "*** target \"{}\" has no commands or deps that could create it",
                        output.display(&self.ctx.symtab)
                    );
                } else if FLAGS.warn_real_no_cmds_or_deps {
                    warn_loc!(
                        &self.ctx.symtab,
                        n.loc.as_ref(),
                        "warning: target \"{}\" has no commands or deps that could create it",
                        output.display(&self.ctx.symtab)
                    );
                }
            } else if n.actual_inputs.len() == 1 {
                if FLAGS.werror_real_no_cmds {
                    error_loc!(
                        &self.ctx.symtab,
                        n.loc.as_ref(),
                        "*** target \"{}\" has no commands. Should \"{}\" be using .KATI_IMPLICIT_OUTPUTS?",
                        output.display(&self.ctx.symtab),
                        n.actual_inputs[0].display(&self.ctx.symtab)
                    );
                } else if FLAGS.warn_real_no_cmds {
                    warn_loc!(
                        &self.ctx.symtab,
                        n.loc.as_ref(),
                        "warning: target \"{}\" has no commands. Should \"{}\" be using .KATI_IMPLICIT_OUTPUTS?",
                        output.display(&self.ctx.symtab),
                        n.actual_inputs[0].display(&self.ctx.symtab)
                    );
                }
            } else if FLAGS.werror_real_no_cmds {
                error_loc!(
                    &self.ctx.symtab,
                    n.loc.as_ref(),
                    "*** target \"{}\" has no commands that could create output file. Is a dependency missing .KATI_IMPLICIT_OUTPUTS?",
                    output.display(&self.ctx.symtab)
                );
            } else if FLAGS.warn_real_no_cmds {
                warn_loc!(
                    &self.ctx.symtab,
                    n.loc.as_ref(),
                    "warning: target \"{}\" has no commands that could create output file. Is a dependency missing .KATI_IMPLICIT_OUTPUTS?",
                    output.display(&self.ctx.symtab)
                );
            }
        }

        {
            let mut n = n.lock();
            n.has_rule = true;
            n.is_default_target = self.first_rule == Some(output);
            if let Some(cur_rule_vars) = &self.cur_rule_vars
                && !cur_rule_vars.is_empty()
            {
                let v = Vars::new();
                v.merge_from(cur_rule_vars);
                n.rule_vars = Some(Arc::new(v));
            } else {
                n.rule_vars = None
            }
        }

        Ok(n)
    }
}

pub fn make_dep(
    ev: &mut Evaluator,
    ctx: &mut Context,
    targets: Vec<Symbol>,
) -> Result<Vec<NamedDepNode>> {
    let mut db = DepBuilder::new(ev, ctx)?;
    let _tr = ScopedTimeReporter::new("make dep (build)");
    db.build(targets)
}

pub fn is_special_target(output: &Symbol, symtab: &Symtab) -> bool {
    let s = symtab.as_bytes(*output);
    s.starts_with(b".") && !s[1..].starts_with(b".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_suffix_rule() {
        let mut ctx = Context::new();
        let sym1 = ctx.symtab.intern(".c.o");
        let sym2 = ctx.symtab.intern("foo");
        let sym3 = ctx.symtab.intern(".co");
        let sym4 = ctx.symtab.intern(".c.o.b");
        assert!(is_suffix_rule(&sym1, &ctx.symtab));
        assert!(!is_suffix_rule(&sym2, &ctx.symtab));
        assert!(!is_suffix_rule(&sym3, &ctx.symtab));
        assert!(!is_suffix_rule(&sym4, &ctx.symtab));
    }
}
