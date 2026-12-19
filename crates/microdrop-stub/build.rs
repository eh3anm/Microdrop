//! Build script embedding the MicroDrop Windows icon into `microdrop-stub.exe` so every
//! exported 1-click Windows standalone flasher carries the MicroDrop icon automatically.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");

    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icon.ico");
        if let Err(err) = res.compile() {
            println!("cargo:warning=failed to embed Windows icon resource: {err}");
        }
    }
}
