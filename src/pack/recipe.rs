//! `pocketbox.toml`: what goes into an executable, and how it starts.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use wasmtime::{Result, bail};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Recipe {
    /// The executable to write.
    pub output: PathBuf,
    /// The executable whose Linux to start from, instead of the plain one.
    pub from: Option<PathBuf>,
    /// Shell commands to run as root in the guest.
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
    /// The program with its first arguments; those of the user follow.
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
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| wasmtime::format_err!("{}: {e}", path.display()))?;
        let mut recipe =
            Self::parse(&text).map_err(|e| wasmtime::format_err!("{}: {e}", path.display()))?;
        // Paths are relative to the recipe.
        let dir = path.parent().unwrap_or(Path::new(""));
        recipe.output = dir.join(&recipe.output);
        recipe.from = recipe.from.map(|from| dir.join(from));
        for add in &mut recipe.add {
            *add = dir.join(&*add).display().to_string();
        }
        Ok(recipe)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let recipe: Self = toml::from_str(text)?;
        if let Some(start) = &recipe.start {
            if start.command.is_empty() {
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
                pocketbox::private::check(guest)?;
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
