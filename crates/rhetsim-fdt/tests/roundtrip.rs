use rhetsim_fdt::{ChosenPatch, Fdt};
use std::path::{Path, PathBuf};

fn reference(name: &str) -> PathBuf {
    let dir = if name == "riscv-virt-advanced.dtb" {
        "server"
    } else {
        "embedded"
    };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../platforms/reference")
        .join(dir)
        .join(name)
}

#[test]
fn roundtrip_reference_dtbs() {
    for name in [
        "riscv-virt.dtb",
        "riscv-virt-advanced.dtb",
        "riscv-virt-u74.dtb",
        "riscv-virt-c908.dtb",
        "riscv-virt-c908-full.dtb",
    ] {
        let bytes = std::fs::read(reference(name)).expect(name);
        let fdt = Fdt::parse(&bytes).unwrap_or_else(|error| panic!("{name}: {error}"));
        let encoded = fdt.to_bytes().expect("serialize");
        let decoded = Fdt::parse(&encoded).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(fdt, decoded, "{name}");
    }
}

#[test]
fn prints_reference_tree() {
    let bytes = std::fs::read(reference("riscv-virt-advanced.dtb")).expect("dtb");
    let fdt = Fdt::parse(&bytes).expect("parse");
    let dts = fdt.to_dts();
    assert!(dts.contains("riscv,isa = \"rv64imafdc_"));
    assert!(dts.contains("interrupt-controller@c000000"));
    assert!(dts.contains("serial@10000000"));
}

#[test]
fn patches_chosen() {
    let bytes = std::fs::read(reference("riscv-virt.dtb")).expect("dtb");
    let patched = rhetsim_fdt::patch_chosen_bytes(
        &bytes,
        &ChosenPatch {
            bootargs: Some("console=ttyS0".into()),
            initrd: Some((0x8100_0000, 0x8100_1000)),
        },
    )
    .expect("patch");

    let fdt = Fdt::parse(&patched).expect("parse");
    let chosen = fdt.find("/chosen").expect("chosen");
    assert_eq!(chosen.string("bootargs"), Some("console=ttyS0"));
    assert_eq!(
        chosen.cells("linux,initrd-start"),
        Some(vec![0, 0x8100_0000])
    );
    assert_eq!(chosen.cells("linux,initrd-end"), Some(vec![0, 0x8100_1000]));
}
