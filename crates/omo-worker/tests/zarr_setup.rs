#[path = "support/zarr.rs"]
mod zarr;

#[test]
fn offline_fixture_covers_groups_publication_and_tail_blocks() {
    let fixture = zarr::Fixture::small();
    let coarse = &fixture.groups["res_0p1"];
    let fine = &fixture.groups["res_0p05"];

    assert_eq!(fixture.groups.len(), 2);
    assert_eq!(coarse.resolution, "res_0p1");
    assert_eq!(fine.resolution, "res_0p05");
    assert_eq!(coarse.initializations, vec![100, 200]);
    assert_eq!(coarse.max_lead_hours, vec![0, 5]);
    assert_eq!(fine.max_lead_hours, vec![0, 5]);
    assert_eq!(coarse.lead_hours, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(coarse.shape[1], 6);
    assert_eq!(coarse.chunk_shape[1], 4);
    assert_eq!(coarse.shape[1] % coarse.chunk_shape[1], 2);
    assert_eq!(coarse.fill_value, Some(-9999.0));
    assert!(coarse.values.contains(&None));
    assert_ne!(coarse.values[0], fine.values[0]);
}

#[test]
fn controlled_transport_checks_generation_and_injects_faults() {
    use zarr::{ControlledTransport, Fixture, Response};

    let fixture = Fixture::small();
    let transport = ControlledTransport::from_fixture(&fixture);

    assert_eq!(transport.credential, zarr::TEST_CREDENTIAL);
    assert_eq!(
        transport.get("res_0p1/chunk", Some(7)),
        Response::Ok {
            generation: 7,
            bytes: b"chunk-0p1".to_vec(),
        }
    );
    assert_eq!(
        transport.get("res_0p1/chunk", Some(8)),
        Response::PreconditionFailed
    );

    transport.queue(
        "res_0p05/chunk",
        vec![Response::Status(429), Response::Missing],
    );
    assert_eq!(
        transport.get("res_0p05/chunk", Some(9)),
        Response::Status(429)
    );
    assert_eq!(transport.get("res_0p05/chunk", Some(9)), Response::Missing);
    assert_eq!(transport.requests().len(), 4);
}

#[test]
fn fixture_storage_uses_an_isolated_temporary_directory() {
    let directory = zarr::TempFixtureDir::new();
    assert!(directory.path().is_dir());
}
