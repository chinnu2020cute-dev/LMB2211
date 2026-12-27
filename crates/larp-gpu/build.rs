//! Compiles D3D12 Memory Allocator and the layer's two C functions over it (`d3d12ma/`), for
//! `src/texheap.rs`. Only a Windows target has D3D12.

fn main() {
    println!("cargo:rerun-if-changed=d3d12ma");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-env-changed=DXC");
    println!("cargo:rustc-check-cfg=cfg(pt_filtered_contact)");
    let fixtures: [(&str, &[&str]); 2] = [("mesh_record", &["ms", "ps"]), ("mesh_inline_cbv", &["ms", "ps", "cs"])];
    for (name, _) in fixtures {
        println!("cargo:rerun-if-changed=tests/fixtures/mesh_multidraw/{name}.hlsl");
    }
    if let Some(dxc) = std::env::var_os("DXC") {
        let dir = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        for (name, stage) in fixtures.iter().flat_map(|(name, stages)| stages.iter().map(move |stage| (name, stage))) {
            let status = std::process::Command::new(&dxc)
                .args(["-T", &format!("{stage}_6_6"), "-E", stage, "-Fo"])
                .arg(dir.join(format!("{name}_{stage}.dxil")))
                .arg(format!("tests/fixtures/mesh_multidraw/{name}.hlsl"))
                .status().expect("compile mesh parity fixture");
            assert!(status.success(), "mesh parity fixture failed to compile");
        }
        println!("cargo:rustc-cfg=mesh_record_fixture");

        // Optional variant only. Keep the shipped DXIL for builds without DXC.
        let contact = "src/pt/shaders/pt_contact_ao.hlsl";
        println!("cargo:rerun-if-changed={contact}");
        println!("cargo:rerun-if-changed=src/pt/shaders/pt_common.hlsli");
        let status = std::process::Command::new(&dxc)
            .args(["-T", "cs_6_6", "-E", "main", "-HV", "2021", "-O3"])
            .args(["-Qstrip_reflect", "-Qstrip_debug", "-WX", "-DPT_AO_FILTERED", "-Fo"])
            .arg(dir.join("pt_contact_filtered.dxil"))
            .arg(contact)
            .status()
            .expect("compile filtered PT contacts");
        assert!(status.success(), "filtered PT contact shader failed to compile");
        println!("cargo:rustc-cfg=pt_filtered_contact");
    }
    println!("cargo:rustc-check-cfg=cfg(mesh_record_fixture)");
    println!("cargo:rustc-link-arg=/EXPORT:D3D12SDKVersion,DATA");
    println!("cargo:rustc-link-arg=/EXPORT:D3D12SDKPath,DATA");
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .define("_DISABLE_CONSTEXPR_MUTEX_CONSTRUCTOR", None)
        .include("d3d12ma")
        .file("d3d12ma/D3D12MemAlloc.cpp")
        .file("d3d12ma/shim.cpp")
        .warnings(false)
        .compile("larp_d3d12ma");
    cc::Build::new()
        .file("d3d12ma/seh_guard.c")
        .warnings(false)
        .compile("larp_seh_guard");
}
