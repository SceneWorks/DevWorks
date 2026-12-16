use super::*;
use serde_json::{Value, json};

#[test]
fn official_inventory_and_model_order_are_exact_for_each_backend() {
    let expected = [
        (
            Backend::Mlx,
            [
                (
                    20,
                    33_727_807_576,
                    "b12e238a2bf640af4554debe662877dc8cee49a2c72616cc37c2eefcb7966e7d",
                ),
                (
                    26,
                    61_198_762_244,
                    "adea0a03fa5fd9de6c67166819d20ae02074f75287eb7d09d49b7181d5a91621",
                ),
                (
                    55,
                    113_675_734_287,
                    "6160fec2e56d7d5e798d1739d291c6e8bbd7abdb9baef3a51d07befb8bc0c735",
                ),
                (
                    32,
                    55_586_114_863,
                    "945065355eef5a18402881cade5b423ee7f90b20fb5856426027132160ed69ca",
                ),
            ],
        ),
        (
            Backend::Candle,
            [
                (
                    35,
                    33_727_657_070,
                    "ad93b2f91b3f6ef9b7c640389f7ba0a08c4544fc93db786a8f9e7288b4052c02",
                ),
                (
                    37,
                    61_198_611_586,
                    "5cbd1fbeefb14a3a25520aa3fff09acab22c272e3e5b63c660a8c5fe17d8fc41",
                ),
                (
                    55,
                    113_675_734_287,
                    "c4c17984d5fb3fbf5dbcf34ad6c6091a7fd8475991ff9323442b67e9b206169f",
                ),
                (
                    32,
                    55_586_114_863,
                    "bc56fd073aeec08f59112188374efbd36eb7150736cfb6ab6c5a3b821bbc3033",
                ),
            ],
        ),
    ];
    for (backend, expected) in expected {
        let snapshots = official_snapshots(backend).unwrap();
        assert_eq!(
            snapshots
                .iter()
                .map(|s| (s.model, s.build))
                .collect::<Vec<_>>(),
            [
                (Model::Qwen4, Build::Q4),
                (Model::Qwen4, Build::Q8),
                (Model::Qwen4, Build::Bf16),
                (Model::Qwen38, Build::Bf16),
            ]
        );
        for (snapshot, (count, bytes, id)) in snapshots.iter().zip(expected) {
            assert_eq!(snapshot.files.len(), count);
            assert_eq!(snapshot.download_bytes(), bytes);
            assert_eq!(snapshot.installed_bytes(), bytes);
            assert_eq!(snapshot.identity.as_str(), id);
            assert_eq!(snapshot.backend, backend);
        }
        let config = snapshots[0]
            .files
            .iter()
            .find(|f| f.install_path == "config.json")
            .unwrap();
        assert_eq!(config.repository_path, "q4/config.json");
        assert!(
            snapshots[2]
                .files
                .iter()
                .any(|f| f.install_path == ".gitattributes")
        );
        assert!(matches!(
            snapshots[3].capabilities.default_effort,
            EffortName::XHigh
        ));
        assert!(matches!(
            &snapshots[3].capabilities.efforts[..],
            [EffortName::Low, EffortName::Medium, EffortName::XHigh]
        ));
    }
}

#[test]
fn model_evidence_uses_its_own_immutable_origin() {
    let commit = EvidenceSource::GitCommit("d8c63bc1c47a01dd8ca035d9b72250de6ef4b7ba");
    assert_eq!(Model::Qwen4.manifest().source, commit);
    assert_eq!(Model::Qwen38.manifest().source, commit);
    assert_eq!(MemorySource::Qwen38Mlx.evidence().source, commit);
    assert_eq!(MemorySource::Qwen38Cuda.evidence().source, commit);
    assert_eq!(
        MemorySource::Qwen4Matrix.evidence().source,
        EvidenceSource::ReleaseTag("runtime-2026.12.0")
    );
}

#[test]
fn measured_qualification_and_estimated_load_floor_have_distinct_scopes() {
    let mlx = official_snapshots(Backend::Mlx).unwrap();
    let cuda = official_snapshots(Backend::Candle).unwrap();
    assert_eq!(mlx[0].estimated_load_floor.host_bytes, 23_055_017_040);
    assert_eq!(mlx[0].estimated_load_floor.device_bytes, None);
    assert_eq!(
        mlx[0].memory_qualifications[0].scope,
        MemoryScope::MlxEmulatedHostConversation
    );
    assert_eq!(
        mlx[0].memory_qualifications[0].qualified_capacity_bytes,
        Some(36 << 30)
    );
    assert_eq!(
        mlx[0].memory_qualifications[1].scope,
        MemoryScope::MlxResidentConversation
    );
    assert_eq!(
        cuda[1].estimated_load_floor.device_bytes,
        Some(38_240_453_440)
    );
    assert_eq!(
        cuda[1].memory_qualifications[0].qualified_capacity_bytes,
        Some(40 << 30)
    );
    assert_eq!(
        cuda[1].memory_qualifications[0].available_at_start_bytes,
        Some(42_448_400_384)
    );
    assert_eq!(
        cuda[1].memory_qualifications[0].source,
        MemorySource::Qwen4Matrix
    );
    assert_eq!(
        cuda[3].estimated_load_floor.device_bytes,
        Some(69_453_758_470)
    );
    assert_eq!(
        cuda[3].memory_qualifications[0].scope,
        MemoryScope::CudaLoadDeviceUsage
    );
    assert_eq!(
        cuda[3].memory_qualifications[0].qualified_capacity_bytes,
        None
    );
}

fn edited(pointer: &str, replacement: Value) -> Result<[Snapshot; 8], CatalogError> {
    let mut value: Value = serde_json::from_str(DATA).unwrap();
    *value.pointer_mut(pointer).unwrap() = replacement;
    parse(&value.to_string())
}

#[test]
fn catalog_rejects_mutated_pins_and_inventory_even_for_well_formed_file_hashes() {
    assert!(
        edited("/artifacts/qwen4-mlx-q4/revision", json!("main"))
            .unwrap_err()
            .to_string()
            .ends_with("provenance")
    );
    assert!(
        edited("/artifacts/qwen4-mlx-q4/files/0/2", json!("0".repeat(64)))
            .unwrap_err()
            .to_string()
            .ends_with("identity")
    );
    assert!(
        edited("/artifacts/qwen4-mlx-q4/files/0/2", json!("F".repeat(64)))
            .unwrap_err()
            .to_string()
            .ends_with("SHA-256")
    );
    assert!(
        edited("/artifacts/qwen4-mlx-q4/files/0/1", json!(0))
            .unwrap_err()
            .to_string()
            .ends_with("SHA-256")
    );
    assert!(
        edited("/artifacts/qwen4-mlx-q4/files/0/1", json!(1))
            .unwrap_err()
            .to_string()
            .ends_with("total mismatch")
    );
    assert!(
        edited("/capabilities/qwen4/efforts/1", json!("Medium"))
            .unwrap_err()
            .to_string()
            .ends_with("capabilities")
    );
    assert!(
        edited(
            "/snapshots/0/qualifications/0/scope",
            json!("cuda_load_device_usage")
        )
        .unwrap_err()
        .to_string()
        .ends_with("memory evidence")
    );
}

#[test]
fn catalog_rejects_unsafe_paths_and_file_directory_collisions() {
    for path in [
        "q4/../escape",
        "q4\\config.json",
        "/q4/config.json",
        "q4/CONIN$",
        "q4/prohibited?.json",
        "q4/prohibited%2F.json",
        "q4/config.json ",
        "q8/config.json",
        "q4/config.json",
        "q4/Config.json",
        "q4/config.json/child",
    ] {
        let error = edited("/artifacts/qwen4-mlx-q4/files/0/0", json!(path))
            .unwrap_err()
            .to_string();
        assert!(
            error.ends_with("unsafe repository path")
                || error.ends_with("file outside snapshot subfolder")
                || error.ends_with("file or directory path collision"),
            "{path}: {error}"
        );
    }
}

#[test]
fn same_files_under_a_different_manifest_have_a_different_identity() {
    let mut data: CatalogData = serde_json::from_str(DATA).unwrap();
    let row = &data.snapshots[0];
    let artifact = data.artifacts.get_mut(&row.artifact).unwrap();
    let files = validate_files(artifact).unwrap();
    let original = snapshot_digest(row, artifact, &files);
    assert_eq!(original, row.identity);

    artifact.manifest_sha256 = "f".repeat(64);
    assert_ne!(snapshot_digest(row, artifact, &files), original);
}

#[test]
fn inventory_order_does_not_change_identity() {
    let mut value: Value = serde_json::from_str(DATA).unwrap();
    value["artifacts"]["qwen4-mlx-q4"]["files"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_eq!(
        parse(&value.to_string()).unwrap()[0].identity,
        official_snapshots(Backend::Mlx).unwrap()[0].identity
    );
}

#[test]
fn catalog_rejects_duplicate_capability_and_artifact_keys_in_raw_json() {
    for key in ["qwen4", "qwen4-mlx-q4"] {
        let entry = format!("\"{key}\": {{");
        let duplicate = format!("\"{key}\": null, {entry}");
        let raw = DATA.replacen(&entry, &duplicate, 1);
        let error = parse(&raw).unwrap_err().to_string();
        assert!(
            error.ends_with(&format!("duplicate JSON member {key:?}")),
            "{error}"
        );
    }
}

#[test]
fn live_installed_build_identity_and_snapshot_bindings_are_exact_and_deterministic() {
    use devworks_core::services::evals::sealed_comparison::{
        BaseModelFamily, BuildQuantizationTier,
    };
    use devworks_core::services::router::qualified_adapter::ADAPTER_INSTALLED_BUILD_MISMATCH;

    // Missing or malformed installed binary digests MUST fail closed.
    assert_eq!(live_installed_build_identity(Backend::Mlx, None), None);
    assert_eq!(live_installed_build_identity(Backend::Mlx, Some("")), None);
    assert_eq!(
        live_installed_build_identity(Backend::Mlx, Some("not-a-sha256")),
        None
    );
    assert_eq!(
        live_installed_build_identity(Backend::Mlx, Some(&"A".repeat(64))),
        None
    );

    let bin_a = "1".repeat(64);
    let bin_b = "2".repeat(64);
    let mlx_a = live_installed_build_identity(Backend::Mlx, Some(&bin_a)).unwrap();
    let mlx_a2 = live_installed_build_identity(Backend::Mlx, Some(&bin_a)).unwrap();
    let mlx_b = live_installed_build_identity(Backend::Mlx, Some(&bin_b)).unwrap();
    let cuda_a = live_installed_build_identity(Backend::Candle, Some(&bin_a)).unwrap();
    mlx_a.validate().unwrap();
    mlx_b.validate().unwrap();
    cuda_a.validate().unwrap();
    assert_eq!(mlx_a, mlx_a2);
    assert_ne!(
        mlx_a.installed_build_digest, mlx_b.installed_build_digest,
        "different installed binaries with identical metadata must produce distinct build digests"
    );
    let mismatch = mlx_b.mismatch_reasons(
        &mlx_a.installed_build_digest,
        &mlx_a.platform,
        &mlx_a.runtime_tag,
        &mlx_a.backend,
    );
    assert_eq!(mismatch.len(), 1);
    assert_eq!(mismatch[0].block_code(), ADAPTER_INSTALLED_BUILD_MISMATCH);
    assert_ne!(mlx_a.installed_build_digest, cuda_a.installed_build_digest);
    assert_eq!(mlx_a.platform, "macos-arm64");
    assert_eq!(mlx_a.backend, "mlx");
    assert_eq!(mlx_a.runtime_tag, RUNTIME_TAG);
    assert_eq!(cuda_a.platform, "windows-x86_64");
    assert_eq!(cuda_a.backend, "candle");
    assert_eq!(cuda_a.runtime_tag, RUNTIME_TAG);

    for backend in [Backend::Mlx, Backend::Candle] {
        let snaps = official_snapshots(backend).unwrap();
        assert_eq!(snaps.len(), 4);
        for snap in snaps {
            let cfg_sha = snap
                .config_sha256()
                .expect("official snapshot has config.json");
            assert!(is_sha256_hex(cfg_sha));
            let binding = snap
                .base_model_binding()
                .expect("official snapshot yields BaseModelBinding");
            binding.validate().unwrap();
            assert_eq!(binding.config_sha256, cfg_sha);
            assert_eq!(binding.repo_id, snap.publisher_source.repository);
            assert_eq!(binding.revision, snap.publisher_source.revision);
            match snap.model {
                Model::Qwen4 => assert_eq!(binding.family, BaseModelFamily::Qwen4Moe),
                Model::Qwen38 => assert_eq!(binding.family, BaseModelFamily::Qwen38Dense),
            }
            match snap.build {
                Build::Q4 => assert_eq!(snap.build.quantization_tier(), BuildQuantizationTier::Q4),
                Build::Q8 => assert_eq!(snap.build.quantization_tier(), BuildQuantizationTier::Q8),
                Build::Bf16 => {
                    assert_eq!(snap.build.quantization_tier(), BuildQuantizationTier::Bf16)
                }
            }
        }
    }
}
