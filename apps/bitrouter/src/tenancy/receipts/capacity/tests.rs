use super::*;
use anyhow::{Result, ensure};
fn failure(code: ErrorCode) -> anyhow::Error {
    anyhow::anyhow!("{code:?}")
}

#[cfg(any(feature = "otel-http", feature = "otel-grpc"))]
#[test]
fn metrics_keep_total_live_potentials_while_policy_uses_uncovered() -> Result<()> {
    let mut accounting = Accounting::default();
    for uncovered in 0..3 {
        accounting.reserve(0, uncovered).map_err(failure)?;
    }
    ensure!(accounting.observed(3) == Some((3 * RESERVATION, 0, 3, 0)));
    ensure!(accounting.observed(2).is_none());
    accounting.totals.uncovered = 0;
    accounting.totals.unknown = 3;
    ensure!(accounting.observed(3) == Some((3 * RESERVATION, 0, 3, 3)));
    accounting
        .reserve_physical_write(100, true)
        .map_err(failure)?;
    ensure!(accounting.physical_write_reserved() == 100);
    ensure!(accounting.observed(3) == Some((3 * RESERVATION, 0, 3, 3)));
    accounting.finish_physical_write(100).map_err(failure)?;
    ensure!(accounting.physical_write_reserved() == 0);
    ensure!(accounting.observed(3) == Some((3 * RESERVATION, 0, 3, 3)));
    Ok(())
}

#[cfg(any(feature = "otel-http", feature = "otel-grpc"))]
#[test]
fn inconsistent_live_reservations_are_not_observed() {
    let mut accounting = Accounting::default();
    let valid = Totals {
        live: 1,
        uncovered: 1,
        reserved: RESERVATION,
        ..Default::default()
    };
    accounting.totals = valid;
    assert_eq!(accounting.observed(1), Some((RESERVATION, 0, 1, 0)));
    for invalid in [
        Totals {
            uncovered: 2,
            ..valid
        },
        Totals {
            reserved: RESERVATION - 1,
            ..valid
        },
        Totals {
            reserved: RESERVATION + 1,
            ..valid
        },
        Totals {
            live: u64::MAX / RESERVATION + 1,
            reserved: 0,
            ..valid
        },
    ] {
        accounting.totals = invalid;
        assert!(accounting.observed(u64::MAX).is_none(), "{invalid:?}");
    }
}

#[test]
fn configured_receipt_gates_reject_independently_without_partial_reservation() -> Result<()> {
    use crate::config::tenancy::capacity::Receipts;

    // Keep every other gate open so each refusal identifies this byte budget.
    for (high_water_bytes, fits) in [
        (2 * RESERVATION - 1, false),
        (2 * RESERVATION, true),
        (2 * RESERVATION + 1, true),
    ] {
        let mut state = Accounting::configured(&Receipts {
            high_water_bytes,
            ..Default::default()
        });
        state
            .initialize(
                Inventory {
                    live_bytes: RESERVATION,
                    ..Default::default()
                },
                u64::MAX,
            )
            .map_err(failure)?;
        let before = state.totals;
        ensure!(state.ready(0, 0) == fits);
        let reserved = state.reserve(0, 0);
        if fits {
            reserved.map_err(failure)?;
            ensure!(state.totals.reserved == RESERVATION && state.totals.uncovered == 1);
        } else {
            ensure!(reserved == Err(ErrorCode::CapacityExceeded) && state.totals == before);
        }
    }
    for tenant_gate in [false, true] {
        for count in [2, 3, 4] {
            let limits = Receipts {
                unknown_instance: Some(if tenant_gate { 8 } else { 3 }),
                unknown_tenant: Some(if tenant_gate { 3 } else { 2 }),
                ..Default::default()
            };
            let mut state = Accounting::configured(&limits);
            state
                .initialize(
                    Inventory {
                        unknown_count: count,
                        ..Default::default()
                    },
                    u64::MAX,
                )
                .map_err(failure)?;
            let tenant_unknown = if tenant_gate { count } else { 0 };
            if tenant_gate {
                ensure!(
                    state.globally_ready(),
                    "instance budget masked tenant boundary"
                );
            }
            let before = state.totals;
            ensure!(state.ready(tenant_unknown, 0) == (count < 3));
            let reserved = state.reserve(tenant_unknown, 0);
            if count < 3 {
                reserved.map_err(failure)?;
                ensure!(state.totals.uncovered == 1 && state.totals.reserved == RESERVATION);
            } else {
                ensure!(reserved == Err(ErrorCode::CapacityExceeded) && state.totals == before);
            }
        }
    }
    Ok(())
}

#[test]
fn configured_free_space_floors_have_byte_exact_boundaries_and_release() -> Result<()> {
    use crate::config::tenancy::capacity::Receipts;

    let admission = 3 * RESERVATION;
    for free in [admission - 1, admission, admission + 1] {
        let mut state = Accounting::configured(&Receipts {
            admission_free_bytes: admission,
            maintenance_free_bytes: RESERVATION,
            ..Default::default()
        });
        state
            .initialize(Inventory::default(), free)
            .map_err(failure)?;
        let fits = free >= admission;
        let before = state.totals;
        ensure!(state.ready(0, 0) == fits);
        let reserved = state.reserve(0, 0);
        if fits {
            reserved.map_err(failure)?;
        } else {
            ensure!(reserved == Err(ErrorCode::CapacityExceeded) && state.totals == before);
        }
        ensure!(state.reserve_physical_write(1, false).is_ok() == fits);
        ensure!(state.physical_write_reserved == u64::from(fits));
        if fits {
            state.finish_physical_write(1).map_err(failure)?;
            state.reserve_physical_write(1, false).map_err(failure)?;
            state.finish_physical_write(1).map_err(failure)?;
        }
    }
    for floor in [RESERVATION - 1, RESERVATION, RESERVATION + 1] {
        let mut state = Accounting::configured(&Receipts {
            admission_free_bytes: 2 * RESERVATION,
            maintenance_free_bytes: floor,
            ..Default::default()
        });
        state
            .initialize(Inventory::default(), 2 * RESERVATION)
            .map_err(failure)?;
        let fits = floor <= RESERVATION;
        ensure!(state.ready(0, 0) == fits);
        let reserved = state.reserve_physical_write(RESERVATION, false);
        if fits {
            reserved.map_err(failure)?;
            state.finish_physical_write(RESERVATION).map_err(failure)?;
            state
                .reserve_physical_write(RESERVATION, false)
                .map_err(failure)?;
            state.finish_physical_write(RESERVATION).map_err(failure)?;
        } else {
            ensure!(reserved == Err(ErrorCode::CapacityExceeded));
        }
        ensure!(state.physical_write_reserved == 0 && state.totals == Totals::default());
        // Maintenance still fits the physical volume even if ordinary work cannot.
        state
            .reserve_physical_write(2 * RESERVATION, true)
            .map_err(failure)?;
        ensure!(state.reserve_physical_write(1, true) == Err(ErrorCode::CapacityExceeded));
        state
            .finish_physical_write(2 * RESERVATION)
            .map_err(failure)?;
        ensure!(state.ready(0, 0) == fits);
    }
    Ok(())
}

#[test]
fn future_completion_and_physical_writes_share_fresh_free_space() -> Result<()> {
    let mut state = Accounting::default();
    state
        .initialize(Inventory::default(), ADMISSION_FLOOR)
        .map_err(failure)?;
    state.reserve(0, 0).map_err(failure)?;
    let physical = ADMISSION_FLOOR - MAINTENANCE_FLOOR - RESERVATION;
    state
        .reserve_physical_write(physical, false)
        .map_err(failure)?;
    ensure!(!state.ready(0, 1));
    ensure!(state.reserve_physical_write(1, false) == Err(ErrorCode::CapacityExceeded));
    state.finish_physical_write(physical).map_err(failure)?;
    ensure!(state.ready(0, 1) && state.totals.reserved == RESERVATION);
    state.free = ADMISSION_FLOOR - 1;
    ensure!(!state.ready(0, 1));
    ensure!(state.reserve_physical_write(1, false).is_err());
    state.reserve_physical_write(1, true).map_err(failure)?;
    Ok(())
}

#[test]
fn management_physical_fit_ignores_logical_history_and_unknown_limits() -> Result<()> {
    let mut state = Accounting::default();
    state
        .initialize(
            Inventory {
                unknown_count: u64::MAX,
                live_bytes: u64::MAX,
                ..Default::default()
            },
            ADMISSION_FLOOR,
        )
        .map_err(failure)?;
    ensure!(!state.globally_ready());
    state.reserve_physical_write(1, false).map_err(failure)?;
    state.finish_physical_write(1).map_err(failure)?;
    state.free = 7;
    state.reserve_physical_write(7, true).map_err(failure)?;
    ensure!(state.reserve_physical_write(1, true).is_err());
    state.finish_physical_write(7).map_err(failure)?;
    ensure!(state.finish_physical_write(1).is_err() && state.fenced);
    Ok(())
}

#[test]
fn restored_history_and_pending_sources_have_no_live_row_count_limit() -> Result<()> {
    let mut state = Accounting::default();
    state
        .initialize(
            Inventory {
                technical_bytes: 0,
                bytes: u64::MAX,
                rows: u64::MAX,
                history_bytes: u64::MAX,
                history_rows: u64::MAX,
                oauth_bytes: u64::MAX,
                live_bytes: 17,
                unknown_count: 100_001,
                unknown_digest: [7; 32],
            },
            u64::MAX,
        )
        .map_err(failure)?;
    ensure!(state.totals.bytes == 17 && state.totals.unknown == 100_001 && !state.fenced);
    ensure!(state.globally_ready());
    state.limits.unknown_instance = Some(1000);
    ensure!(!state.globally_ready());
    Ok(())
}

#[test]
fn configured_unknown_limits_and_overflow_are_checked_without_partial_reservation() -> Result<()> {
    let limits = crate::config::tenancy::capacity::Receipts {
        unknown_tenant: Some(128),
        high_water_bytes: 101 * RESERVATION,
        ..Default::default()
    };
    let mut state = Accounting::configured(&limits);
    for count in 0..101 {
        state.reserve(0, count).map_err(failure)?;
    }
    ensure!(!state.ready(0, 101));
    let before = state.totals;
    ensure!(state.reserve(0, 101).is_err() && state.totals == before);
    ensure!(
        state.reserve_physical_write(u64::MAX, true).is_err() && state.physical_write_reserved == 0
    );
    let mut state = Accounting::default();
    state.totals.unknown = u64::MAX;
    state.totals.uncovered = 1;
    ensure!(!state.globally_ready());
    Ok(())
}

#[test]
fn archive_watermark_precedes_admission_refusal_and_stops_below_three_quarters() {
    let mut accounting = Accounting::default();
    let high_water = accounting.limits.high_water_bytes;
    let watermark = high_water - high_water / 4;
    accounting.totals.bytes = watermark - 1;
    assert!(!accounting.archive_needed());
    accounting.totals.bytes = watermark;
    assert!(accounting.archive_needed());
    assert!(
        accounting.globally_ready(),
        "archive starts while the next completion still fits"
    );
    accounting.totals.bytes -= RESERVATION;
    accounting.totals.reserved = RESERVATION;
    assert!(
        accounting.archive_needed(),
        "future completion custody contributes to pressure"
    );
    accounting.totals.bytes -= 1;
    assert!(!accounting.archive_needed());
    accounting.totals.reserved = u64::MAX;
    assert!(accounting.archive_needed(), "overflow cannot hide pressure");
    accounting.totals.bytes = 0;
    assert!(
        !accounting.archive_needed(),
        "no inline class remains to archive"
    );

    accounting.limits.high_water_bytes = u64::MAX;
    accounting.totals.reserved = 0;
    accounting.totals.bytes = u64::MAX - u64::MAX / 4;
    assert!(
        accounting.archive_needed(),
        "watermark does not multiply into overflow"
    );
    accounting.totals.bytes -= 1;
    assert!(!accounting.archive_needed());
}

#[test]
fn optional_diagnostics_share_original_bytes_but_never_acquire_send_capacity() -> Result<()> {
    let limits = crate::config::tenancy::capacity::Receipts {
        high_water_bytes: 2 * RESERVATION,
        ..Default::default()
    };
    let mut state = Accounting::configured(&limits);
    state
        .initialize(Inventory::default(), u64::MAX)
        .map_err(failure)?;
    let original = state.totals;
    for _ in 0..128 {
        state
            .reserve_optional_provider(
                65536,
                crate::tenancy::storage::estimate(65536).map_err(failure)?,
            )
            .map_err(failure)?;
        ensure!(
            state.totals.live == original.live
                && state.totals.reserved == original.reserved
                && state.totals.uncovered == original.uncovered
        );
        state
            .finish_optional_provider(
                65536,
                crate::tenancy::storage::estimate(65536).map_err(failure)?,
                false,
            )
            .map_err(failure)?;
        ensure!(state.totals == original && !state.fenced && state.ready(0, 0));
    }
    state
        .reserve_optional_provider(RESERVATION, 1)
        .map_err(failure)?;
    ensure!(state.reserve_optional_provider(1, 1) == Err(ErrorCode::CapacityExceeded));
    ensure!(!state.fenced && state.ready(0, 0));
    state
        .finish_optional_provider(RESERVATION, 1, true)
        .map_err(failure)?;
    ensure!(
        state.totals.bytes == 0
            && state.totals.technical_bytes == RESERVATION
            && state.totals.live == 0
            && state.physical_write_reserved == 0
    );
    Ok(())
}

#[test]
fn optional_counter_refusal_is_atomic_and_never_sets_financial_storage_fence() -> Result<()> {
    let mut state = Accounting::configured(&crate::config::tenancy::capacity::Receipts::default());
    state
        .initialize(Inventory::default(), u64::MAX)
        .map_err(failure)?;
    state
        .reserve_optional_provider(128, 1024)
        .map_err(failure)?;
    let original = state.totals;
    ensure!(state.finish_optional_provider(128, 1025, false).is_err());
    ensure!(state.finish_optional_provider(129, 1024, false).is_err());
    ensure!(
        state.totals == original
            && state.physical_write_reserved == 1024
            && !state.fenced
            && state.ready(0, 0)
    );
    state
        .finish_optional_provider(128, 1024, false)
        .map_err(failure)?;
    ensure!(
        state.totals.technical_bytes == 0 && state.physical_write_reserved == 0 && !state.fenced
    );
    Ok(())
}
