//! Command lines. They follow `git worktree`, so a caller can swap the subcommand's name.

use crate::Result;

/// `git layerfs add`: the arguments of `git worktree add`, with the path set apart.
#[derive(Debug, PartialEq)]
pub struct Add {
    /// Options for `git worktree add`, in the order given.
    pub options: Vec<String>,
    pub path: String,
    pub commit: Option<String>,
}

impl Add {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        let mut options = Vec::new();
        let mut positional = Vec::new();
        let mut rest = arguments.iter();
        while let Some(argument) = rest.next() {
            match argument.as_str() {
                "--" => positional.extend(rest.by_ref().cloned()),
                "-b" | "-B" => {
                    let branch = rest
                        .next()
                        .ok_or_else(|| format!("`{argument}` needs a branch name"))?;
                    options.extend([argument.clone(), branch.clone()]);
                }
                "-f" | "--force" | "-d" | "--detach" | "-q" | "--quiet" | "--track"
                | "--no-track" | "--guess-remote" | "--no-guess-remote" => {
                    options.push(argument.clone());
                }
                // What `add` does anyway. Git must not hear it: LayerFS needs an empty folder.
                "--checkout" => {}
                other if other.starts_with('-') && other != "-" => {
                    return Err(format!("`add` does not support `{other}`"));
                }
                _ => positional.push(argument.clone()),
            }
        }
        let mut positional = positional.into_iter();
        let path = positional.next().ok_or("`add` needs a path")?;
        let commit = positional.next();
        if positional.next().is_some() {
            return Err("`add` takes one path and one commit-ish".to_owned());
        }
        Ok(Self {
            options,
            path,
            commit,
        })
    }
}

#[derive(Debug, PartialEq)]
pub struct Remove {
    pub force: bool,
    pub path: String,
}

impl Remove {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        let mut force = false;
        let mut path = None;
        for argument in arguments {
            match argument.as_str() {
                "-f" | "--force" => force = true,
                "--" => {}
                other if other.starts_with('-') => {
                    return Err(format!("`remove` does not support `{other}`"));
                }
                _ if path.is_some() => return Err("`remove` takes one worktree".to_owned()),
                _ => path = Some(argument.clone()),
            }
        }
        let path = path.ok_or("`remove` needs a worktree")?;
        Ok(Self { force, path })
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Prune {
    pub dry_run: bool,
    pub verbose: bool,
}

impl Prune {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        let mut prune = Self::default();
        for argument in arguments {
            match argument.as_str() {
                "-n" | "--dry-run" => prune.dry_run = true,
                "-v" | "--verbose" => prune.verbose = true,
                other => return Err(format!("`prune` does not support `{other}`")),
            }
        }
        Ok(prune)
    }
}

#[derive(Debug, PartialEq)]
pub enum Mount {
    /// Every worktree of every repository this user has used `git layerfs add` in.
    All,
    One(String),
}

impl Mount {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        match arguments {
            [all] if all == "--all" => Ok(Self::All),
            [path] if !path.starts_with('-') => Ok(Self::One(path.clone())),
            _ => Err("`mount` takes `--all` or one worktree".to_owned()),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Warm {
    pub path: String,
}

impl Warm {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        match arguments {
            [] => Ok(Self {
                path: ".".to_owned(),
            }),
            [path] if !path.starts_with('-') => Ok(Self { path: path.clone() }),
            _ => Err("`warm` takes at most one worktree".to_owned()),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum SyncTarget {
    All,
    One(String),
}

#[derive(Debug, PartialEq)]
pub struct Sync {
    pub target: SyncTarget,
    pub min_mb: u64,
    pub idle_secs: u64,
}

impl Sync {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        let mut all = false;
        let mut path = None;
        let mut min_mb = 0_u64;
        let mut idle_secs = 0_u64;
        let mut rest = arguments.iter();
        while let Some(argument) = rest.next() {
            match argument.as_str() {
                "--all" => all = true,
                "--min-mb" => {
                    let value = rest.next().ok_or("`--min-mb` needs a number")?;
                    min_mb = value
                        .parse()
                        .map_err(|_| format!("invalid `--min-mb` value `{value}`"))?;
                }
                "--idle" => {
                    let value = rest.next().ok_or("`--idle` needs a number of seconds")?;
                    idle_secs = value
                        .parse()
                        .map_err(|_| format!("invalid `--idle` value `{value}`"))?;
                }
                other if other.starts_with('-') => {
                    return Err(format!("`sync` does not support `{other}`"));
                }
                _ if path.is_some() => return Err("`sync` takes at most one worktree".to_owned()),
                _ => path = Some(argument.clone()),
            }
        }
        if all && path.is_some() {
            return Err("`sync` takes `--all` or one worktree, not both".to_owned());
        }
        let target = match (all, path) {
            (true, _) => SyncTarget::All,
            (false, Some(path)) => SyncTarget::One(path),
            (false, None) => SyncTarget::One(".".to_owned()),
        };
        Ok(Self {
            target,
            min_mb,
            idle_secs,
        })
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Gc {
    pub all: bool,
}

impl Gc {
    pub fn parse(arguments: &[String]) -> Result<Self> {
        match arguments {
            [] => Ok(Self { all: false }),
            [all] if all == "--all" => Ok(Self { all: true }),
            _ => Err("`gc` takes no arguments or `--all`".to_owned()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn add_finds_the_path_before_or_after_the_options() {
        let want = Add {
            options: words("-b feat --no-track"),
            path: "/w".to_owned(),
            commit: Some("origin/main".to_owned()),
        };
        for line in [
            "/w -b feat --no-track origin/main",
            "-b feat --no-track /w origin/main",
        ] {
            assert_eq!(Add::parse(&words(line)).unwrap(), want, "{line}");
        }
        let checkout = Add::parse(&words("--checkout /w")).unwrap();
        assert!(checkout.options.is_empty());
    }

    #[test]
    fn options_that_would_be_ignored_are_refused() {
        for line in ["--no-checkout /w", "--orphan /w", "--lock /w", "-b", ""] {
            assert!(Add::parse(&words(line)).is_err(), "{line}");
        }
        assert!(Prune::parse(&words("--expire now")).is_err());
        assert!(Remove::parse(&words("--warm /w")).is_err());
        assert!(Mount::parse(&words("--all /w")).is_err());
        assert_eq!(Warm::parse(&[]).unwrap(), Warm { path: ".".into() });
        assert_eq!(
            Warm::parse(&words("/w")).unwrap(),
            Warm { path: "/w".into() }
        );
        assert_eq!(
            Sync::parse(&words("--all --min-mb 64 --idle 15")).unwrap(),
            Sync {
                target: SyncTarget::All,
                min_mb: 64,
                idle_secs: 15,
            }
        );
        assert!(Sync::parse(&words("--all /w")).is_err());
        assert_eq!(Gc::parse(&[]).unwrap(), Gc { all: false });
        assert_eq!(Gc::parse(&words("--all")).unwrap(), Gc { all: true });
    }
}
