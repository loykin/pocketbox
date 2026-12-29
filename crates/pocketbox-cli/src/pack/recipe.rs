//! `pocketbox.toml` or `pocketbox.json`: what goes into an executable, and how it starts.
//! `schema.json` says the same for editors.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use wasmtime::{Result, bail};

/// What recipes are called if nothing else is said.
const NAMES: [&str; 2] = ["pocketbox.toml", "pocketbox.json"];

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Recipe {
    /// For editors.
    #[serde(rename = "$schema")]
    _schema: Option<String>,
    /// The executable to write.
    pub output: PathBuf,
    /// What to start from instead of the plain Linux: an executable made by `pack`, or a container
    /// image, as `debian:13-slim` or a file `image.tar` of `docker save`.
    pub from: Option<PathBuf>,
    /// The folder of the guest where steps run and the executable starts.
    pub workdir: Option<String>,
    /// Variables for the steps and whatever runs later.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Who runs what does not say it, but for the steps, which root runs.
    pub user: Option<String>,
    /// What to do in the guest, in this order. Each is kept until it or one before it changes.
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Shell commands to run as root in the guest, all at once.
    #[serde(default)]
    pub run: Vec<String>,
    /// `HOST_PATH:/GUEST_PATH` of what to add after that.
    #[serde(default)]
    pub add: Vec<String>,
    /// The guest that runs the commands.
    #[serde(default)]
    pub build: Build,
    /// How the executable starts; without it, it is a pocketbox to give a command to.
    pub start: Option<Start>,
}

#[derive(Debug, Deserialize)]
#[serde(try_from = "Written")]
pub enum Step {
    /// A shell command.
    Run(String),
    /// A file or folder of the host, relative to the recipe, and its place in the guest, relative
    /// to `workdir`. Of a folder, that is where its contents go.
    Copy {
        from: PathBuf,
        to: String,
        /// Paths in the folder to leave out.
        exclude: Vec<String>,
    },
}

/// A step as it is in the file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Written {
    run: Option<String>,
    copy: Option<PathBuf>,
    to: Option<String>,
    exclude: Option<Vec<String>>,
}

impl TryFrom<Written> for Step {
    type Error = &'static str;

    fn try_from(step: Written) -> std::result::Result<Self, Self::Error> {
        match (step.run, step.copy, step.to, step.exclude) {
            (Some(command), None, None, None) => Ok(Self::Run(command)),
            (None, Some(from), Some(to), exclude) if !to.is_empty() => Ok(Self::Copy {
                from,
                to,
                exclude: exclude.unwrap_or_default(),
            }),
            _ => Err(
                "a step is { run = \"COMMAND\" } or { copy = \"HOST_PATH\", to = \"GUEST_PATH\" }",
            ),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Build {
    pub mem: Option<u32>,
    pub cpus: Option<u32>,
    #[serde(default)]
    pub allow_hosts: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Start {
    /// The program with its first arguments; those of the user follow. Without it, what the image
    /// starts.
    #[serde(default)]
    pub command: Vec<String>,
    /// Whether it is one for a terminal.
    #[serde(default)]
    pub terminal: bool,
    pub mem: Option<u32>,
    pub cpus: Option<u32>,
    #[serde(default)]
    pub allow_hosts: Vec<String>,
    /// Where the guest has the directory in which the executable is started.
    pub work: Option<String>,
    /// The file beside the executable that keeps the changes to the guest's files.
    pub state: Option<String>,
    /// Folders of the guest that each user keeps on their computer, apart from the state.
    #[serde(default)]
    pub private: Vec<String>,
    /// Environment, for a program without a terminal.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Seconds after which a program without a terminal is ended.
    pub timeout: Option<u64>,
    /// Further options of `pocketbox exec` or `pocketbox shell`.
    #[serde(default)]
    pub options: Vec<String>,
}

impl Recipe {
    /// The one in this folder.
    pub fn find() -> Result<PathBuf> {
        let mut found = NAMES.iter().map(PathBuf::from).filter(|p| p.exists());
        match (found.next(), found.next()) {
            (Some(one), None) => Ok(one),
            (Some(_), _) => bail!("there are {} here: name one with -f", NAMES.join(" and ")),
            _ => bail!("there is no {} here: name one with -f", NAMES.join(" or ")),
        }
    }

    pub fn read(path: &Path) -> Result<Self> {
        let wrong = |e: wasmtime::Error| wasmtime::format_err!("{}: {e}", path.display());
        let text = std::fs::read_to_string(path).map_err(|e| wrong(e.into()))?;
        let mut recipe = if path.extension().is_some_and(|e| e == "json") {
            serde_json::from_str::<Self>(&text)
                .map_err(Into::into)
                .and_then(Self::checked)
        } else {
            Self::parse(&text)
        }
        .map_err(wrong)?;
        // Paths are relative to the recipe.
        let dir = path.parent().unwrap_or(Path::new(""));
        recipe.output = dir.join(&recipe.output);
        let archive = |from: &Path| from.extension().is_some_and(|e| e == "tar");
        recipe.from = recipe.from.map(|from| {
            if super::image::is_one(&from) && !archive(&from) {
                from
            } else {
                dir.join(from)
            }
        });
        for step in &mut recipe.steps {
            if let Step::Copy { from, .. } = step {
                *from = dir.join(&*from);
            }
        }
        for add in &mut recipe.add {
            *add = dir.join(&*add).display().to_string();
        }
        Ok(recipe)
    }

    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str::<Self>(text)?.checked()
    }

    fn checked(self) -> Result<Self> {
        let recipe = self;
        if !recipe.steps.is_empty() && !recipe.run.is_empty() {
            bail!("the commands of `run` belong into `steps`, if there are some");
        }
        if recipe
            .workdir
            .as_ref()
            .is_some_and(|dir| !dir.starts_with('/'))
        {
            bail!("workdir is a path from the root of the guest, as /app");
        }
        if let Some(start) = &recipe.start {
            if start.command.is_empty() && !recipe.from.as_deref().is_some_and(super::image::is_one)
            {
                bail!("start.command is empty");
            }
            if start.terminal && (!start.env.is_empty() || start.timeout.is_some()) {
                bail!("start.env and start.timeout are for a program without a terminal");
            }
            if let Some(state) = &start.state
                && (state.is_empty() || state.contains(['/', '\\']))
            {
                bail!("start.state is the name of a file beside the executable");
            }
            for guest in &start.private {
                crate::private::check(guest)?;
            }
        }
        Ok(recipe)
    }
}

impl Start {
    /// The same as arguments of pocketbox.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![if self.terminal { "shell" } else { "exec" }.to_string()];
        let mut option = |name: &str, value: String| args.extend([name.to_string(), value]);
        if let Some(mem) = self.mem {
            option("--mem", mem.to_string());
        }
        if let Some(cpus) = self.cpus {
            option("--cpus", cpus.to_string());
        }
        for host in &self.allow_hosts {
            option("--allow-host", host.clone());
        }
        if let Some(work) = &self.work {
            option("--mount", format!(".:{work}"));
            option("--cwd", work.clone());
        }
        if let Some(state) = &self.state {
            option("--disk", format!("{{dir}}/{state}"));
        }
        for guest in &self.private {
            option("--private", guest.clone());
        }
        for (key, value) in &self.env {
            option("--env", format!("{key}={value}"));
        }
        if !self.terminal {
            // A program may well take longer than a command typed for its answer.
            let seconds = self.timeout.unwrap_or(24 * 60 * 60);
            option("--timeout-ms", (seconds * 1000).to_string());
        }
        args.extend(self.options.iter().cloned());
        args.push("--".into());
        args.extend(self.command.iter().cloned());
        args
    }
}
