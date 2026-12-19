fn main() {
    // XP refuses programs marked for a newer Windows.
    println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:CONSOLE,5.01");
    println!("cargo:rustc-link-arg-bins=/OSVERSION:5.01");
    // Run from memory when started from a USB stick: pulling it out must not crash the app.
    println!("cargo:rustc-link-arg-bins=/SWAPRUN:CD");
}
