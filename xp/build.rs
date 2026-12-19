fn main() {
    // XP refuses programs marked for a newer Windows.
    println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:WINDOWS,5.01");
    println!("cargo:rustc-link-arg-bins=/ENTRY:mainCRTStartup"); // for the tests, which have a plain main
    println!("cargo:rustc-link-arg-bins=/OSVERSION:5.01");
    // openh264's assembly brings its own data section: keep the plain layout XP is known to load.
    println!("cargo:rustc-link-arg-bins=/MERGE:.rodata=.rdata");
    // Run from memory when started from a USB stick: pulling it out must not crash the app.
    println!("cargo:rustc-link-arg-bins=/SWAPRUN:CD");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("kinlink-xp.ico"); // like the app's, but in the old format XP reads
    res.set("ProductName", "Kinlink");
    res.set("FileDescription", "Kinlink for Windows XP");
    res.set("CompanyName", "Abdulkareem Alsaou");
    res.set("OriginalFilename", "Kinlink-XP.exe");
    res.set("LegalCopyright", "Copyright (c) 2026 Abdulkareem Alsaou");
    res.compile().expect("embed icon");
}
