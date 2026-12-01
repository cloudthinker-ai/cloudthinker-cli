fn main() {
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rerun-if-env-changed=CI_COMMIT_SHA");
    let target = std::env::var("TARGET").unwrap_or_default();
    println!("cargo:rustc-env=CLOUDTHINKER_BUILD_TARGET={target}");
    let commit: String = ["GITHUB_SHA", "CI_COMMIT_SHA"]
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect::<String>()
        .to_ascii_lowercase();
    if !commit.is_empty() {
        println!("cargo:rustc-env=CLOUDTHINKER_BUILD_COMMIT={commit}");
    }
}
