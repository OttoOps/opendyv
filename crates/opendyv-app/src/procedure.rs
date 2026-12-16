pub(crate) mod cli;
mod evidence;
pub(crate) mod modes;
mod trace;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashSet};
use std::io::Read;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use trace::SessionTrace;

const VERSION: u32 = 1;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_STEPS: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Draft,
    Verified,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    status: Status,
    inputs: Vec<Input>,
    steps: Vec<Step>,
    checks: Vec<Check>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub name: String,
    pub private: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub action: Action,
    pub target: Option<Target>,
    pub explanation: String,
    pub expected: Option<Check>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Click {},
    Type { input: String },
    Unresolved { gesture: Gesture },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gesture {
    Click,
    Move,
    Drag,
    Scroll,
    Press,
    Hold,
    Hotkey,
    Release,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub role: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    UiVisible { target: Target },
    FileExists { input: String },
    CsvProjection { source: String, output: String, filter_column: String, equals_input: String, columns: Vec<String> },
}

#[derive(Debug)]
pub struct Procedure(Document);

pub type Bindings = BTreeMap<String, String>;

pub struct Reviewed<'a>(&'a mut Procedure);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed,
    Unverifiable,
}

impl Procedure {
    pub fn load(reader: impl Read) -> Result<Self> {
        let mut bytes = Vec::new();
        reader.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= MAX_BYTES, "procedure too large");
        ensure!(bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{'), "expected procedure object");
        let mut doc: Document =
            serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid procedure JSON"))?;
        doc.validate(doc.status == Status::Verified)?;
        doc.status = Status::Draft;
        Ok(Self(doc))
    }

    pub fn to_json(&self) -> Result<String> {
        self.0.validate(self.status() == Status::Verified)?;
        let json = serde_json::to_string(&self.0)?;
        ensure!(json.len() <= MAX_BYTES, "procedure too large");
        Ok(json)
    }

    pub(crate) fn editable(&self) -> Result<String> {
        let pretty = serde_json::to_string_pretty(&self.0)?;
        if pretty.len() <= MAX_BYTES { Ok(pretty) } else { self.to_json() }
    }

    pub(crate) fn open(path: &std::path::Path) -> Result<Self> {
        ensure!(path.is_file(), "procedure file unavailable");
        Self::load(std::fs::File::open(path)?)
    }

    pub(crate) fn save(&self, path: &std::path::Path) -> Result<()> {
        use std::io::Write;
        let json = self.to_json()?;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(std::path::Path::new(".")))?;
        file.write_all(json.as_bytes())?;
        file.persist_noclobber(path).map_err(|e| e.error)?;
        Ok(())
    }

    pub fn status(&self) -> Status {
        self.0.status
    }

    pub fn steps(&self) -> &[Step] {
        &self.0.steps
    }

    pub fn inputs(&self) -> &[Input] {
        &self.0.inputs
    }

    pub fn checks(&self) -> &[Check] {
        &self.0.checks
    }

    fn edit(&mut self) -> &mut Document {
        self.0.status = Status::Draft;
        &mut self.0
    }

    pub fn edit_step(&mut self, index: usize) -> Result<&mut Step> {
        ensure!(index < self.steps().len(), "missing step");
        Ok(&mut self.edit().steps[index])
    }

    pub fn remove_step(&mut self, index: usize) -> Result<()> {
        ensure!(index < self.steps().len(), "missing step");
        let doc = self.edit();
        if let Action::Type { input } = doc.steps.remove(index).action {
            doc.remove_unused_input(&input);
        }
        Ok(())
    }

    pub fn edit_inputs(&mut self) -> &mut Vec<Input> {
        &mut self.edit().inputs
    }

    pub fn edit_checks(&mut self) -> &mut Vec<Check> {
        &mut self.edit().checks
    }

    pub fn parameterize(&mut self, index: usize, input: Input) -> Result<()> {
        ensure!(valid_name(&input.name), "invalid input name");
        ensure!(!self.inputs().iter().any(|i| i.name == input.name), "duplicate input");
        let Some(Step { action: Action::Type { input: old }, .. }) = self.steps().get(index) else {
            anyhow::bail!("expected text entry");
        };
        let old = old.clone();
        let doc = self.edit();
        doc.steps[index].action = Action::Type { input: input.name.clone() };
        doc.remove_unused_input(&old);
        doc.inputs.push(input);
        Ok(())
    }

    pub fn review(&mut self) -> Result<Reviewed<'_>> {
        self.0.validate(true)?;
        Ok(Reviewed(self))
    }

    fn validate_fresh(&self, example: &Bindings, fresh: &Bindings) -> Result<()> {
        self.validate_bindings(example)?;
        self.validate_bindings(fresh)?;
        ensure!(example != fresh, "validation requires fresh inputs");
        for input in self.inputs().iter().filter(|input| input.private) {
            ensure!(example[&input.name] != fresh[&input.name], "private input reused");
        }
        Ok(())
    }

    pub fn validate_bindings(&self, values: &Bindings) -> Result<()> {
        ensure!(
            values.len() == self.inputs().len()
                && self.inputs().iter().all(|i| values.get(&i.name).is_some_and(|v| !v.trim().is_empty())),
            "missing, empty or unexpected input"
        );
        Ok(())
    }
}

impl Reviewed<'_> {
    pub fn validate(
        self,
        example: &Bindings,
        fresh: &Bindings,
        check: impl FnMut(&Check, &Bindings) -> Outcome,
    ) -> Result<()> {
        self.0.edit();
        self.0.validate_fresh(example, fresh)?;
        self.verify_checks(fresh, check)
    }

    pub fn validate_in_session(
        self,
        example: Uuid,
        fresh: Uuid,
        check: impl FnMut(&Check, &Bindings) -> Outcome,
    ) -> Result<()> {
        self.0.edit();
        ensure!(self.0.inputs().is_empty(), "validation requires input bindings");
        ensure!(!example.is_nil() && !fresh.is_nil() && example != fresh, "validation requires a fresh session");
        self.verify_checks(&Bindings::new(), check)
    }

    fn verify_checks(self, fresh: &Bindings, mut check: impl FnMut(&Check, &Bindings) -> Outcome) -> Result<()> {
        let procedure = self.0;
        for step in procedure.steps() {
            let expected = step.expected.as_ref().expect("review requires post-states");
            ensure!(check(expected, fresh) == Outcome::Passed, "step validation did not pass");
        }
        for assertion in procedure.checks() {
            ensure!(check(assertion, fresh) == Outcome::Passed, "result validation did not pass");
        }
        procedure.0.status = Status::Verified;
        Ok(())
    }
}

fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_text(value: &str) -> bool {
    !value.trim().is_empty() && !value.contains(char::is_control)
}

impl Target {
    fn validate(&self) -> Result<()> {
        ensure!(valid_text(&self.role) && valid_text(&self.name), "invalid semantic target");
        Ok(())
    }
}

impl Check {
    fn inputs(&self) -> Vec<&str> {
        match self {
            Self::UiVisible { .. } => vec![],
            Self::FileExists { input } => vec![input],
            Self::CsvProjection { source, output, equals_input, .. } => vec![source, output, equals_input],
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::UiVisible { target } => target.validate()?,
            Self::FileExists { .. } => {}
            Self::CsvProjection { source, output, filter_column, columns, .. } => {
                ensure!(source != output && valid_text(filter_column), "invalid CSV source or filter");
                let mut seen = HashSet::new();
                ensure!(
                    !columns.is_empty() && columns.iter().all(|c| valid_text(c) && seen.insert(c)),
                    "expected distinct CSV columns"
                );
            }
        }
        Ok(())
    }
}

impl Document {
    fn remove_unused_input(&mut self, name: &str) {
        if !self.references(name) {
            self.inputs.retain(|i| i.name != name);
        }
    }

    fn references(&self, name: &str) -> bool {
        self.steps.iter().any(|s| matches!(&s.action, Action::Type { input } if input == name))
            || self
                .checks
                .iter()
                .chain(self.steps.iter().filter_map(|s| s.expected.as_ref()))
                .any(|c| c.inputs().contains(&name))
    }

    fn validate(&self, complete: bool) -> Result<()> {
        ensure!(self.version == VERSION, "unsupported procedure version");
        ensure!(!self.steps.is_empty() && self.steps.len() <= MAX_STEPS, "invalid step count");
        let mut names = HashSet::new();
        for input in &self.inputs {
            ensure!(valid_name(&input.name) && names.insert(input.name.as_str()), "invalid or duplicate input");
        }
        let mut used = HashSet::new();
        for step in &self.steps {
            if let Action::Type { input } = &step.action {
                used.insert(input.as_str());
            }
            if let Some(target) = &step.target {
                target.validate()?;
            }
            if complete {
                ensure!(!matches!(step.action, Action::Unresolved { .. }), "unresolved gesture");
                ensure!(
                    step.target.is_some() && valid_text(&step.explanation) && step.expected.is_some(),
                    "incomplete step"
                );
            }
        }
        for check in self.checks.iter().chain(self.steps.iter().filter_map(|s| s.expected.as_ref())) {
            check.validate()?;
            used.extend(check.inputs());
        }
        ensure!(used.is_subset(&names), "undeclared input");
        if complete {
            ensure!(!self.checks.is_empty(), "missing verification checks");
            ensure!(used == names, "unused input");
        }
        Ok(())
    }
}
