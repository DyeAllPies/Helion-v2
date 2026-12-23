//! Batch script text for a Slurm job.
//!
//! The script holds only the command line. Resources go in the JSON `job`
//! object (slurmrestd never reads `#SBATCH` lines) and the environment goes in
//! `job.environment`, so no job field except the command and its arguments is
//! written here, and those only inside single quotes.

use helion_scheduler::record::JobSpec;

/// Wraps `value` in single quotes, replacing each `'` with `'\''`, so the
/// shell reads it back as one literal word whatever it holds.
pub fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for c in value.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// `#!/bin/bash` and one `exec` line over the quoted command and arguments.
/// A NUL in any word is an error.
pub fn build_script(spec: &JobSpec) -> Result<String, String> {
    if spec.command.is_empty() {
        return Err("command is empty".to_string());
    }
    if spec.command.contains('\0') || spec.args.iter().any(|a| a.contains('\0')) {
        return Err("command and args must not contain NUL".to_string());
    }
    let mut script = String::from("#!/bin/bash\nexec ");
    script.push_str(&shell_quote(&spec.command));
    for arg in &spec.args {
        script.push(' ');
        script.push_str(&shell_quote(arg));
    }
    script.push('\n');
    Ok(script)
}
