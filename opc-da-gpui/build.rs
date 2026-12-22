fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "OPC DA Client (GPUI)");
        res.set("FileDescription", "OPC DA Client (GPUI)");
        res.compile()
            .expect("failed to compile Windows resources (icon)");
    }
}
