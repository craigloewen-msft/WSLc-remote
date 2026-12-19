//! Rewriting `wslc run` / `wslc create` arguments: host bind mounts become
//! NFS-backed guest volumes, and wslc-remote's own `--wslg` flag is taken out.
//! Binds of WSLg's socket directories (`-v /tmp/.X11-unix:/tmp/.X11-unix
//! -v /mnt/wslg:/mnt/wslg`, the usual docker recipe) can't work over NFS, so
//! they are taken out too and turn WSLg on. `--init` is taken out to be put
//! back if wslc has it, and the values wslc.exe reads differently from docker
//! (`-e`, `--env-file`, `--cidfile`) are handed to a callback (see `compat`).
//!
//! Only the options before the image are looked at; everything from the image
//! on is the container's command line and is passed on untouched. Finding the
//! image means knowing which options take a value, so they are listed here as
//! `wslc run --help` documents them.

use crate::bail;
use crate::paths::is_host_path;
use crate::ui::Result;
use crate::wslg::{socket_dir, SocketBind};

#[derive(Debug, PartialEq, Eq)]
pub struct RunArgs {
    pub args: Vec<String>,
    pub wslg: bool,
    /// The caller's binds of WSLg socket directories (which imply `wslg`).
    pub wslg_binds: Vec<SocketBind>,
    /// The `--restart` policy, if one is given.
    pub restart: Option<String>,
    /// Where the `-e`/`--env` values are in `args`: the index, and where
    /// `NAME[=VALUE]` starts in that argument (after `--env=` or `-e`).
    pub env_values: Vec<(usize, usize)>,
    /// `--init` (Some(true)) or `--init=false` (Some(false)), taken out.
    pub init: Option<bool>,
}

impl RunArgs {
    /// `args` for the log, with the `-e NAME=VALUE` values masked: they are
    /// often secrets (tokens, passwords).
    pub fn for_log(&self) -> Vec<String> {
        let mut shown = self.args.clone();
        for &(i, at) in &self.env_values {
            let a = &shown[i];
            if let Some(eq) = a[at..].find('=') {
                shown[i] = format!("{}=***", &a[..at + eq]);
            }
        }
        shown
    }
}

/// Called with a host-path bind source, whether it is read-only, and whether
/// a missing source may be created (`-v`, as docker does, but not
/// `--mount`). Returns the source to use instead (the NFS volume, or a file's
/// Windows path), or None to keep it.
pub type Nfsify<'a> = dyn FnMut(&str, bool, bool) -> Result<Option<String>> + 'a;

/// Called with the long name and value of an option wslc.exe reads
/// differently from docker (`TRANSLATED`). Returns the value to pass instead,
/// or None to leave the option out.
pub type Translate<'a> = dyn FnMut(&str, &str) -> Result<Option<String>> + 'a;

/// Options whose values go through `Translate`.
const TRANSLATED: &[&str] = &["env", "env-file", "cidfile"];

/// Long options of `wslc run`/`create` that take a value. Any other long
/// option is taken to be a switch: if a new wslc option does take a value,
/// its value is mistaken for the image and the binds after it are left alone
/// (they still work, over virtiofs), which beats rewriting the container's
/// own arguments.
const LONG_WITH_VALUE: &[&str] = &[
    "cap-add",
    "cap-drop",
    "cidfile",
    "cpus",
    "dns",
    "dns-option",
    "dns-search",
    "domainname",
    "entrypoint",
    "env",
    "env-file",
    "gpus",
    "health-cmd",
    "health-interval",
    "health-retries",
    "health-start-period",
    "health-timeout",
    "hostname",
    "ip",
    "label",
    "memory",
    "mount",
    "name",
    "network",
    "network-alias",
    "publish",
    "pull",
    "restart",
    "shm-size",
    "stop-signal",
    "stop-timeout",
    "tmpfs",
    "ulimit",
    "user",
    "volume",
    "workdir",
];

/// Short options that take a value (`-e -h -l -m -p -u -v -w`); the others
/// (`-d -i -t -P`) are switches and can be combined, as in `-itv SRC:DST`.
const SHORT_WITH_VALUE: &str = "ehlmpuvw";

/// Rewrite the arguments of `wslc run`/`create`.
pub fn rewrite(args: &[String], nfsify: &mut Nfsify, translate: &mut Translate) -> Result<RunArgs> {
    let mut out = Vec::with_capacity(args.len());
    let mut wslg = false;
    let mut binds = Vec::new();
    let mut restart = None;
    let mut env_values = Vec::new();
    let mut init = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" || !a.starts_with('-') || a == "-" {
            // The image (or an explicit end of options): the rest is the
            // container's command line.
            out.push(a.clone());
            out.extend(it.cloned());
            break;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            if name == "wslg" && inline.is_none() {
                wslg = true;
                continue;
            }
            // A boolean switch in wslc and docker; any other value is left
            // for wslc to reject.
            if name == "init" {
                match inline.map(str::to_ascii_lowercase).as_deref() {
                    None | Some("true" | "1" | "t") => init = Some(true),
                    Some("false" | "0" | "f") => init = Some(false),
                    Some(_) => out.push(a.clone()),
                }
                continue;
            }
            if !LONG_WITH_VALUE.contains(&name) {
                out.push(a.clone());
                continue;
            }
            let value = match inline {
                Some(v) => v.to_string(),
                None => match it.next() {
                    Some(v) => v.clone(),
                    None if matches!(name, "volume" | "mount") => {
                        bail!("--{name} requires an argument")
                    }
                    None => {
                        out.push(a.clone());
                        continue;
                    }
                },
            };
            match name {
                "volume" => push_v(&mut out, None, v_spec(&value, nfsify, &mut binds)?),
                "mount" => push_mount(&mut out, &value, nfsify, &mut binds)?,
                _ => {
                    if name == "restart" {
                        restart = Some(value.clone());
                    }
                    let new = if TRANSLATED.contains(&name) {
                        translate(name, &value)?
                    } else {
                        Some(value.clone())
                    };
                    let Some(new) = new else {
                        continue;
                    };
                    match inline {
                        Some(_) if new == value => out.push(a.clone()),
                        Some(_) => out.push(format!("--{name}={new}")),
                        None => out.extend([a.clone(), new]),
                    }
                    if name == "env" {
                        let at = if inline.is_some() { "--env=".len() } else { 0 };
                        env_values.push((out.len() - 1, at));
                    }
                }
            }
            continue;
        }

        // A cluster of short options: switches, then at most one option that
        // takes a value, either attached (`-v/a:/b`, `-v=/a:/b`) or as the
        // next argument.
        let body = &a[1..];
        let Some(at) = body.find(|c| SHORT_WITH_VALUE.contains(c)) else {
            out.push(a.clone());
            continue;
        };
        let opt = &body[at..at + 1];
        let attached = &body[at + 1..];
        let value = if !attached.is_empty() {
            attached.strip_prefix('=').unwrap_or(attached).to_string()
        } else {
            match it.next() {
                Some(v) => v.clone(),
                None if opt == "v" => bail!("-v requires an argument"),
                None => {
                    out.push(a.clone());
                    continue;
                }
            }
        };
        let switches = (at > 0).then(|| format!("-{}", &body[..at]));
        if opt == "v" {
            push_v(&mut out, switches, v_spec(&value, nfsify, &mut binds)?);
            continue;
        }
        let new = if opt == "e" {
            translate("env", &value)?
        } else {
            Some(value.clone())
        };
        match new {
            Some(new) if new == value => {
                out.push(a.clone());
                if attached.is_empty() {
                    out.push(value);
                }
                if opt == "e" {
                    // `-e` is at 1 + at in `a`; an attached value starts after
                    // it (and after a `=`, as in `-e=NAME=VALUE`).
                    let skip = usize::from(attached.starts_with('='));
                    let at = if attached.is_empty() {
                        0
                    } else {
                        at + 2 + skip
                    };
                    env_values.push((out.len() - 1, at));
                }
            }
            // A changed value (only `-e`'s) is passed split, as wslc 3.0 reads it too.
            Some(new) => {
                out.extend(switches);
                out.extend([format!("-{opt}"), new]);
                env_values.push((out.len() - 1, 0));
            }
            // Left out: keep the switches before it.
            None => out.extend(switches),
        }
    }
    Ok(RunArgs {
        args: out,
        wslg: wslg || !binds.is_empty(),
        wslg_binds: binds,
        restart,
        env_values,
        init,
    })
}

/// `spec` is None for a WSLg socket bind, which WSLg adds back itself.
fn push_v(out: &mut Vec<String>, switches: Option<String>, spec: Option<String>) {
    out.extend(switches);
    if let Some(spec) = spec {
        out.push("-v".into());
        out.push(spec);
    }
}

fn nfsify_host(src: &str, ro: bool, create: bool, nfsify: &mut Nfsify) -> Result<Option<String>> {
    if is_host_path(src) {
        nfsify(src, ro, create)
    } else {
        Ok(None)
    }
}

/// `SRC:DST[:OPTS]`: a host-directory SRC becomes the NFS volume. An `ro`
/// option makes the NFS export read-only too. A WSLg socket directory goes
/// to `binds` instead (None).
fn v_spec(spec: &str, nfsify: &mut Nfsify, binds: &mut Vec<SocketBind>) -> Result<Option<String>> {
    let Some((src, rest)) = spec.split_once(':') else {
        return Ok(Some(spec.to_string()));
    };
    if let Some(dir) = socket_dir(src) {
        binds.push(SocketBind {
            dir,
            dst: rest.to_string(),
        });
        return Ok(None);
    }
    let opts = rest.split_once(':').map(|(_, o)| o).unwrap_or("");
    let ro = opts.split(',').any(|o| o == "ro");
    Ok(Some(match nfsify_host(src, ro, true, nfsify)? {
        Some(vol) => format!("{vol}:{rest}"),
        None => spec.to_string(),
    }))
}

/// `--mount type=bind,source=S,target=T[,readonly]`. wslc's own `--mount`
/// only takes Windows paths as bind sources, so a bind becomes a `-v` spec
/// (with the NFS volume as its source if S is a host directory). Other mount
/// types (volume, tmpfs, ...) are passed on to wslc unchanged.
fn push_mount(
    out: &mut Vec<String>,
    spec: &str,
    nfsify: &mut Nfsify,
    binds: &mut Vec<SocketBind>,
) -> Result<()> {
    let (mut src, mut dst, mut ty, mut ro) = (String::new(), String::new(), String::new(), false);
    for field in spec.split(',') {
        let (key, val) = field.split_once('=').unwrap_or((field, ""));
        match key {
            "type" => ty = val.to_string(),
            "source" | "src" => src = val.to_string(),
            "destination" | "dst" | "target" => dst = val.to_string(),
            "readonly" | "ro" => ro = !matches!(val, "false" | "0"),
            _ => {}
        }
    }
    if ty != "bind" && !ty.is_empty() {
        out.push("--mount".into());
        out.push(spec.to_string());
        return Ok(());
    }
    if dst.is_empty() {
        bail!("--mount missing destination/target: {spec}");
    }
    let dst = if ro { format!("{dst}:ro") } else { dst };
    if let Some(dir) = socket_dir(&src) {
        binds.push(SocketBind { dir, dst });
        return Ok(());
    }
    if let Some(vol) = nfsify_host(&src, ro, false, nfsify)? {
        src = vol;
    }
    push_v(out, None, Some(format!("{src}:{dst}")));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(_: &str, v: &str) -> Result<Option<String>> {
        Ok(Some(v.to_string()))
    }

    fn run(args: &[&str]) -> (RunArgs, Vec<(String, bool)>) {
        let mut seen = Vec::new();
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let r = rewrite(
            &args,
            &mut |src, ro, _| {
                seen.push((src.to_string(), ro));
                Ok(Some(format!("VOL{}", seen.len())))
            },
            &mut same,
        )
        .unwrap();
        (r, seen)
    }

    #[test]
    fn only_v_sources_may_be_created() {
        let mut seen = Vec::new();
        let args: Vec<String> = ["-v", "/a:/a", "--mount", "type=bind,src=/b,dst=/b", "img"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        rewrite(
            &args,
            &mut |src, _, create| {
                seen.push((src.to_string(), create));
                Ok(None)
            },
            &mut same,
        )
        .unwrap();
        assert_eq!(seen, [("/a".to_string(), true), ("/b".to_string(), false)]);
    }

    #[test]
    fn translated_values() {
        // NAME gets a value, GONE is left out, and the files get the path
        // wslc.exe should open; only the options before the image.
        let args: Vec<String> = [
            "-e",
            "NAME",
            "-ite",
            "GONE",
            "-eKEEP=1",
            "-dteNAME",
            "--env=GONE",
            "--env-file",
            "e.env",
            "--cidfile=id",
            "--name",
            "x",
            "img",
            "-e",
            "NAME",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut asked = Vec::new();
        let r = rewrite(&args, &mut |_, _, _| Ok(None), &mut |name, v| {
            asked.push(format!("{name}:{v}"));
            Ok(match v {
                "GONE" => None,
                "NAME" => Some("NAME=v".to_string()),
                "e.env" | "id" => Some(format!("W:\\{v}")),
                _ => Some(v.to_string()),
            })
        })
        .unwrap();
        assert_eq!(
            r.args,
            [
                "-e",
                "NAME=v",
                "-it",
                "-eKEEP=1",
                "-dt",
                "-e",
                "NAME=v",
                "--env-file",
                "W:\\e.env",
                "--cidfile=W:\\id",
                "--name",
                "x",
                "img",
                "-e",
                "NAME",
            ]
        );
        assert_eq!(
            asked,
            [
                "env:NAME",
                "env:GONE",
                "env:KEEP=1",
                "env:NAME",
                "env:GONE",
                "env-file:e.env",
                "cidfile:id"
            ]
        );
        assert_eq!(
            r.for_log(),
            [
                "-e",
                "NAME=***",
                "-it",
                "-eKEEP=***",
                "-dt",
                "-e",
                "NAME=***",
                "--env-file",
                "W:\\e.env",
                "--cidfile=W:\\id",
                "--name",
                "x",
                "img",
                "-e",
                "NAME",
            ]
        );
    }

    #[test]
    fn init_is_taken_out() {
        let init = |a: &[&str]| {
            let (r, _) = run(a);
            (r.init, r.args)
        };
        assert_eq!(
            init(&["--init", "img"]),
            (Some(true), vec!["img".to_string()])
        );
        assert_eq!(
            init(&["--init=false", "img"]),
            (Some(false), vec!["img".to_string()])
        );
        assert_eq!(
            init(&["--init=T", "img"]),
            (Some(true), vec!["img".to_string()])
        );
        assert_eq!(
            init(&["--init=maybe", "img"]),
            (None, vec!["--init=maybe".to_string(), "img".to_string()])
        );
        assert_eq!(init(&["img", "--init"]).0, None);
    }

    #[test]
    fn binds_become_volumes() {
        let (r, seen) = run(&[
            "-v",
            "/src:/w",
            "--volume=./x:/x:ro,z",
            "-v=named:/n",
            "-v",
            "/anon",
            "img",
        ]);
        assert_eq!(
            r.args,
            [
                "-v",
                "VOL1:/w",
                "-v",
                "VOL2:/x:ro,z",
                "-v",
                "named:/n",
                "-v",
                "/anon",
                "img"
            ]
        );
        assert_eq!(
            seen,
            [("/src".to_string(), false), ("./x".to_string(), true)]
        );
        assert!(!r.wslg);
    }

    #[test]
    fn short_option_forms() {
        let (r, seen) = run(&["-itv", "/a:/a", "-v/b:/b", "-dv=/c:/c", "-e", "X", "img"]);
        assert_eq!(
            r.args,
            ["-it", "-v", "VOL1:/a", "-v", "VOL2:/b", "-d", "-v", "VOL3:/c", "-e", "X", "img"]
        );
        assert_eq!(seen.len(), 3);
    }

    #[test]
    fn container_command_is_untouched() {
        // Option values that look like options, then the image: nothing after
        // the image is the caller's to rewrite, not even `-v` or `--wslg`.
        let args = [
            "--name",
            "-v",
            "-e",
            "--wslg",
            "--rm",
            "--env=A=1",
            "-w/x",
            "img",
            "grep",
            "-v",
            "/src:/w",
            "--mount",
            "type=bind,src=/a,dst=/b",
            "--wslg",
        ];
        let (r, seen) = run(&args);
        assert_eq!(r.args, args);
        assert!(seen.is_empty() && !r.wslg);

        let (r, _) = run(&["-v", "/a:/a", "--", "img", "-v", "/b:/b"]);
        assert_eq!(r.args, ["-v", "VOL1:/a", "--", "img", "-v", "/b:/b"]);
    }

    #[test]
    fn mounts() {
        let (r, seen) = run(&[
            "--mount",
            "type=bind,source=/a,target=/b,readonly",
            "--mount=type=volume,src=data,dst=/d",
            "--mount",
            "type=bind,src=/c,dst=/c,ro=false",
            "--mount",
            "type=tmpfs,dst=/t",
            "img",
        ]);
        assert_eq!(
            r.args,
            [
                "-v",
                "VOL1:/b:ro",
                "--mount",
                "type=volume,src=data,dst=/d",
                "-v",
                "VOL2:/c",
                "--mount",
                "type=tmpfs,dst=/t",
                "img"
            ]
        );
        assert_eq!(seen, [("/a".to_string(), true), ("/c".to_string(), false)]);
    }

    #[test]
    fn restart_policy() {
        let policy = |a: &[&str]| run(a).0.restart;
        assert_eq!(
            policy(&["--restart", "always", "img"]).as_deref(),
            Some("always")
        );
        assert_eq!(policy(&["--restart=no", "img"]).as_deref(), Some("no"));
        assert_eq!(policy(&["img", "--restart", "always"]), None);
    }

    #[test]
    fn env_values_are_masked_for_the_log() {
        let args = [
            "-e",
            "A=1",
            "--env",
            "B",
            "--env=C=2",
            "-eD=3",
            "-e=E=4",
            "-ite",
            "F=5",
            "-itG=6",
            "-dteH=7",
            "--env=I",
            "img",
            "-e",
            "J=8",
        ];
        let (r, _) = run(&args);
        assert_eq!(r.args, args, "the real command keeps the values");
        assert_eq!(
            r.for_log(),
            [
                "-e",
                "A=***",
                "--env",
                "B",
                "--env=C=***",
                "-eD=***",
                "-e=E=***",
                "-ite",
                "F=***",
                // Not an -e: `-itG=6` has no option that takes a value.
                "-itG=6",
                "-dteH=***",
                "--env=I",
                "img",
                // The container's own command line is left alone.
                "-e",
                "J=8",
            ]
        );
    }

    #[test]
    fn wslg_is_consumed() {
        let (r, _) = run(&["--rm", "--wslg", "img", "xterm"]);
        assert_eq!(r.args, ["--rm", "img", "xterm"]);
        assert!(r.wslg);
    }

    #[test]
    fn wslg_socket_binds_turn_on_wslg() {
        let (r, seen) = run(&[
            "-itv",
            "/tmp/.X11-unix:/tmp/.X11-unix",
            "--volume=/mnt/wslg/:/mnt/wslg",
            "--mount",
            "type=bind,src=/mnt/wslg,dst=/w,readonly",
            "-v",
            "/mnt/wslg/runtime-dir:/r",
            "img",
        ]);
        assert!(seen.iter().all(|(s, _)| s == "/mnt/wslg/runtime-dir"));
        assert_eq!(r.args, ["-it", "-v", "VOL1:/r", "img"]);
        assert!(r.wslg);
        let dsts: Vec<_> = r
            .wslg_binds
            .iter()
            .map(|b| (b.dir, b.dst.as_str()))
            .collect();
        assert_eq!(
            dsts,
            [
                ("/tmp/.X11-unix", "/tmp/.X11-unix"),
                ("/mnt/wslg", "/mnt/wslg"),
                ("/mnt/wslg", "/w:ro")
            ]
        );
    }

    #[test]
    fn kept_when_nfsify_declines() {
        let args = vec!["-v".to_string(), "/nope:/x".to_string()];
        let r = rewrite(&args, &mut |_, _, _| Ok(None), &mut same).unwrap();
        assert_eq!(r.args, ["-v", "/nope:/x"]);
    }

    #[test]
    fn errors() {
        let mut never = |_: &str, _: bool, _: bool| -> Result<Option<String>> { unreachable!() };
        for args in [
            &["-v"][..],
            &["--rm", "-itv"],
            &["--mount", "type=bind,src=/a"],
        ] {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            assert!(rewrite(&args, &mut never, &mut same).is_err(), "{args:?}");
        }
    }
}
