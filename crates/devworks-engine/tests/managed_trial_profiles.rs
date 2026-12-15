mod common;
use common::*;
use devworks_adapters::storage::sqlite::managed_profiles::SqliteManagedProfiles;
use devworks_core::{
    ports::{IdKind, IdSource},
    protocol::{Counter, ProjectId, provider::Digest},
    services::evals::managed_profile::{Arm, ProfileKey, ProfileStores},
};
use std::collections::BTreeSet;

fn digest(s: &str) -> Digest {
    Digest::try_from(devworks_core::fingerprint::sha256_hex(s.as_bytes())).unwrap()
}

#[test]
fn each_case_arm_and_repetition_reopens_its_own_private_application_store() {
    let h = Harness::new();
    let parent = h.open();
    let baseline = read(&*parent, |s| s.router().connections(None, 2));
    let [embedded] = baseline.as_slice() else {
        panic!("expected exactly one built-in connection");
    };
    assert_eq!(embedded.id, id("embedded-local"));
    assert_eq!(embedded.profile, "EmbeddedLocal");
    assert!(embedded.credential_ref.is_none());
    let mut parent_connection = embedded.clone();
    parent_connection.id = id("parent-connection");
    parent_connection.name = "Parent provider".into();
    parent_connection.profile = "CompatibleChat".into();
    parent_connection.endpoint = "https://parent-provider.example.invalid/v1".into();
    parent_connection.local_free = false;
    parent_connection.state_reason = None;
    parent_connection.credential_ref = Some(id("parent-credential"));
    parent_connection.credential_revision = 1;
    parent_connection.credential_epoch = Some(parent.info().restore_epoch);
    write(&*parent, move |tx| {
        tx.router().put_connection(&parent_connection, None)
    })
    .unwrap();
    let factory = SqliteManagedProfiles::new(h.root.clone(), h.clock(), h.ids.clone());
    let mut keys = BTreeSet::new();
    let mut stores = BTreeSet::new();
    let mut selected = None;
    let initial = read(&*parent, |s| s.router().tier_cursor("Low"));
    for case in ["first", "second"] {
        let mut identical_assignment = None;
        for arm in [Arm::Baseline, Arm::Candidate] {
            for repetition in 1..=2 {
                let key = ProfileKey {
                    parent_store: parent.info().store_id,
                    restore_epoch: Counter::new(parent.info().restore_epoch).unwrap(),
                    project: ProjectId(id("source-project")),
                    campaign: id("campaign"),
                    proposal: id("proposal"),
                    preparation: digest("source"),
                    case_identity: digest(case),
                    snapshot: digest(&format!("frozen {case}")),
                    arm,
                    repetition,
                };
                let opened = factory.open(&key, None).unwrap();
                let child = &opened.store;
                let identity = child.info().store_id;
                assert_ne!(identity, parent.info().store_id);
                assert!(keys.insert(key.digest().unwrap().as_str().to_owned()));
                assert!(stores.insert(identity.0.as_str().to_owned()));
                let local = opened
                    .ids
                    .provision(&key.case_identity, || Ok(opened.ids.next_id(IdKind::Link)))
                    .unwrap();
                assert_eq!(
                    identical_assignment.get_or_insert_with(|| local.clone()),
                    &local
                );
                assert_eq!(
                    read(&**child, |s| s.router().connections(None, 2)),
                    baseline
                );
                assert_eq!(read(&**child, |s| s.router().tier_cursor("Low")), 0);
                if case == "first" && arm == Arm::Candidate && repetition == 2 {
                    write(&**child, |tx| tx.router().advance_tier_cursor("Low", 0)).unwrap();
                    selected = Some((key, identity));
                }
            }
        }
    }
    let (key, child_id) = selected.unwrap();
    assert!(factory.open(&key, Some(&parent.info().store_id)).is_err());
    let reopened = factory.open(&key, Some(&child_id)).unwrap();
    assert_eq!(read(&*reopened.store, |s| s.router().tier_cursor("Low")), 1);
    assert_eq!(read(&*parent, |s| s.router().tier_cursor("Low")), initial);
}
