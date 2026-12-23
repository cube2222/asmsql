fn main() {
    // Google's C++ Snappy from Homebrew, as a baseline.
    println!("cargo:rustc-link-search=/opt/homebrew/opt/snappy/lib");
    println!("cargo:rustc-link-lib=snappy");
}
