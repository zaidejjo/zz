//! Phase D: `dis` command extracted from `main.rs`.
//!
//! Contains `dis_cmd` and `dis_file`.

use std::collections::{HashMap, HashSet};
use std::process::ExitCode;
use std::sync::Arc;

use zz_ir::{codec, dis, lower, raise};
use zz_runtime::vm::Compiler;

use super::helpers::resolve_run_entry;

/// `zz dis [--vm [--stats]] [<file.zzc|file.zz>]` dispatch entry.
pub(crate) fn dis_cmd(rest: &[String]) -> ExitCode {
    let summary = rest.iter().any(|a| a == "--stats");
    let vm = summary || rest.iter().any(|a| a == "--vm");
    let file = rest.iter().find(|a| !a.starts_with('-'));
    match dis_file(file, vm, summary) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("zz: {msg}");
            ExitCode::FAILURE
        }
    }
}

/// `zz dis <file>`: disassemble `.zzc` bytes (or a `.zz` program lowered
/// in memory) to stable text.
fn dis_file(path: Option<&String>, vm: bool, summary: bool) -> Result<(), String> {
    let usage = if vm {
        "zz dis --vm [--stats] [<file.zzc|file.zz>]"
    } else {
        "zz dis [<file.zzc|file.zz>]"
    };
    let show_ops = !summary;
    let path = resolve_run_entry(
        path,
        usage,
        "provide a .zzc file or a .zz file to disassemble",
    )?;
    if path.ends_with(".zzc") {
        let bytes = std::fs::read(&path).map_err(|e| format!("zz: cannot read {path}: {e}"))?;
        let module = codec::decode(&bytes).map_err(|e| format!("zz: invalid .zzc: {e}"))?;
        if vm {
            // Raised chunks carry no source map; ops print without sites.
            let chunk =
                raise::raise(&module).map_err(|e| format!("zz: bytecode raise failed: {e}"))?;
            print!(
                "{}",
                crate::vm_disasm::render_module(&path, "", &chunk, show_ops)
            );
            return Ok(());
        }
        print!("{}", dis::disassemble(&module));
        return Ok(());
    }
    let prep = crate::commands::run::prepare_run(&path, &[], None)?;
    for (i, program) in prep.programs.iter().enumerate() {
        let native_names: Arc<HashSet<String>> =
            Arc::new(prep.interp.natives.keys().cloned().collect());
        let chunk = Compiler::compile_program_typed_with_resolutions(
            program,
            prep.types.clone(),
            HashMap::new(),
            prep.structs.clone(),
            prep.enums.clone(),
            native_names,
            prep.resolutions.clone(),
        );
        let name = prep
            .files
            .get(i)
            .map(|(n, _)| n.clone())
            .unwrap_or_default();
        if vm {
            let source = prep
                .files
                .get(i)
                .map(|(_, s)| s.as_str())
                .unwrap_or_default();
            print!(
                "{}",
                crate::vm_disasm::render_module(&name, source, &chunk, show_ops)
            );
            continue;
        }
        let module = lower::lower_typed(&chunk, &prep.funcs)
            .map_err(|e| format!("zz: ir lower failed: {e}"))?;
        println!("; module {name}");
        print!("{}", dis::disassemble(&module));
    }
    Ok(())
}
