use std::env;

use anyhow::{Context, Result};
use vergen::EmitBuilder;

const VERGEN_GIT_SHA: &str = "VERGEN_GIT_SHA";
const VERGEN_ENV_VARS: &[&str] = &[VERGEN_GIT_SHA, "VERGEN_GIT_BRANCH", "VERGEN_GIT_DIRTY"];

pub fn main() -> Result<()> {
    // If these values are set explicitly, then forward those through, rather than looking
    // them up using vergen.
    if env::var_os(VERGEN_GIT_SHA).is_some() {
        for var_name in VERGEN_ENV_VARS.iter() {
            let value = env::var(var_name)
                .with_context(|| format!("unable to lookup {var_name}"))
                .context(
                    "unable to forward version-related environment variables (VERGEN_GIT_*)",
                )?;
            println!("cargo:rustc-env={var_name}={value}");
        }
    } else {
        EmitBuilder::builder()
            .git_branch()
            .git_sha(/* short */ false)
            .git_dirty(/* include_untracked */ true)
            .emit()?;
    }

    Ok(())
}
