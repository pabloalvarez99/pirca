use pirca::jail::{self, Exec, Limits, Mount, Network, NoSink, Spec, Stdio};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(split) = args.iter().position(|arg| arg == "--") else {
        eprintln!("usage: pirca __jail [--net] -- command");
        std::process::exit(2);
    };
    let mut mounts = pirca::policy::system_mounts();
    mounts.push(Mount::Tmpfs { target: "/tmp".into(), size_mb: 64, mode: 0o1777 });
    let network = if args[..split].iter().any(|arg| arg == "--net") { Network::Host } else { Network::Isolated };
    let spec = Spec { mounts, network, hostname: "pirca".into(), limits: Limits { processes: 4096, open_files: 65536 } };
    let env = vec![("PATH".to_string(), "/usr/local/bin:/usr/bin:/bin".to_string()), ("HOME".to_string(), "/tmp".to_string()), ("TERM".to_string(), std::env::var("TERM").unwrap_or_default())];
    let exec = Exec { argv: args[split + 1..].to_vec(), env, cwd: "/".into(), stdio: Stdio::Inherit, side_channel: false, timeout: None };
    match jail::run(&spec, &exec, &mut NoSink) {
        Ok(outcome) => {
            eprintln!("pirca: {:?} {:?}", outcome.exit, outcome.usage);
            std::process::exit(outcome.exit.status());
        }
        Err(error) => {
            eprintln!("pirca: {error}");
            std::process::exit(error.exit_code());
        }
    }
}
