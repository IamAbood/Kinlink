fn main() {
    // XP refuses programs marked for a newer Windows.
    println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:CONSOLE,5.01");
    println!("cargo:rustc-link-arg-bins=/OSVERSION:5.01");
    // openh264's assembly brings its own data section: keep the plain layout XP is known to load.
    println!("cargo:rustc-link-arg-bins=/MERGE:.rodata=.rdata");
    // Run from memory when started from a USB stick: pulling it out must not crash the app.
    println!("cargo:rustc-link-arg-bins=/SWAPRUN:CD");
}
