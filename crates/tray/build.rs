//! Adds the icon and tells Windows to use its current controls and sharp text.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    {
        const ICON: &str = "../client/assets/dyskova.ico";
        println!("cargo:rerun-if-changed={ICON}");
        let mut resource = winresource::WindowsResource::new();
        for (id, name) in [("2", "sync"), ("3", "bad"), ("4", "off")] {
            println!("cargo:rerun-if-changed=assets/{name}.ico");
            resource.set_icon_with_id(&format!("assets/{name}.ico"), id);
        }
        resource
            .set_icon_with_id(ICON, "1")
            .set("FileDescription", "Dyskova")
            .set("ProductName", "Dyskova");
        resource.set_manifest(
            r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency><dependentAssembly>
    <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
      processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
  </dependentAssembly></dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3"><windowsSettings>
    <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true</dpiAware>
    <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
  </windowsSettings></application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
    <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
  </requestedPrivileges></security></trustInfo>
</assembly>"#,
        );
        resource.compile().expect("the icon cannot be added; is the Windows SDK installed?");
    }
}
