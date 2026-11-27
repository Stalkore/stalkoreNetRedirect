#[cfg(windows)]
fn main() {
    if let Err(error) = stalkore_net_redirect::redirect::run() {
        eprintln!("stalkore-net-redirect: {error}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Network redirection requires Windows.");
    std::process::exit(1);
}
