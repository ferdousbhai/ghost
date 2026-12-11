fn main() {
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    let env = ghostd::env::current();
    let home = ghostd::env::home(&env);
    // Subcommands own their narrower lifecycle: the token command touches only XDG state.
    let code = match args.first().map(String::as_str) {
        Some("api-token") => {
            let path = ghostd::token::api_token_path(&env, &home);
            ghostd::token::api_token_command(&args[1..], &path, &mut std::io::stdout(), &mut std::io::stderr())
        }
        _ => ghostd::daemon::main(&args, env.clone(), &home),
    };
    std::process::exit(code);
}
