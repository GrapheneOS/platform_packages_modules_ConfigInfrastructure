use protobuf_codegen::Codegen;

fn main() {
    let proto_files = vec!["../../proto/aflags.proto"];
    for path in &proto_files {
        println!("cargo:rerun-if-changed={path}");
    }
    Codegen::new()
        .pure()
        .include("../../proto")
        .inputs(proto_files)
        .cargo_out_dir("aflags_proto")
        .run_from_script();
}
