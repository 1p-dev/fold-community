fn main() {
    // libgit2-sys references registry and CryptoAPI symbols (RegOpenKeyExW,
    // CryptAcquireContextA, GetNamedSecurityInfoW) that live in advapi32.
    // Larger consumers link it transitively via other deps, but this crate's
    // own test binary does not — link it explicitly on Windows.
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() {
        println!("cargo:rustc-link-lib=advapi32");
    }
}
