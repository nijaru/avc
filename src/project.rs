//! CLI project discovery and filesystem arguments relative to the caller.
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

type Result<T> = super::Result<T>;

pub(super) struct Project {
    pub(super) root: PathBuf,
    relative_directory: PathBuf,
}

impl Project {
    pub(super) fn locate(explicit: Option<PathBuf>) -> Result<Self> {
        if let Some(root) = explicit {
            return Ok(Self {
                root,
                relative_directory: PathBuf::new(),
            });
        }
        let directory = std::env::current_dir()?;
        for root in directory.ancestors() {
            match fs::symlink_metadata(root.join(".avc")) {
                // Stop even at a broken marker. The usual repository opener
                // validates it; an outer store must never be used instead.
                Ok(_) => {
                    return Ok(Self {
                        root: root.to_owned(),
                        relative_directory: directory.strip_prefix(root)?.to_owned(),
                    });
                }
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err("no AVC project found in this directory or its parents; use `avc --experimental init` or `--repository DIR`".into())
    }

    pub(super) fn scope_paths(
        &self,
        from: Option<&Path>,
        paths: Vec<PathBuf>,
    ) -> Result<Vec<Vec<Vec<u8>>>> {
        let prefix = if from.is_some() {
            Path::new("")
        } else {
            &self.relative_directory
        };
        paths
            .into_iter()
            .map(|path| {
                if path.as_os_str().is_empty() {
                    return Err(
                        "scope paths must not be empty (use '.' for a recursive scan)".into(),
                    );
                }
                let mut parts = Vec::new();
                for component in prefix.components().chain(path.components()) {
                    match component {
                        Component::Normal(name) => parts.push(name.as_encoded_bytes().to_vec()),
                        Component::CurDir => {}
                        _ => {
                            return Err(
                                "scope paths must be relative and must not contain '..'".into()
                            );
                        }
                    }
                }
                Ok(parts)
            })
            .collect()
    }
}
