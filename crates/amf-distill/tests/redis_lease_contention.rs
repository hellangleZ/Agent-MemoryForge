//! Integration test for RedisDistillQueue lease-contention handling (requires `AMF_TEST_REDIS_URL`).
//! Owns its test binary (single test, isolated Redis DB 14) so queue URL env override is race-free.

use amf_distill::{new_job, DistillJob, DistillQueue, DistillSettings, RedisDistillQueue};

#[tokio::test]
async fn lease_contention_does_not_hot_spin_or_starve_other_jobs() {
    let Ok(url) = std::env::var("AMF_TEST_REDIS_URL") else {
        return;
    };
    let base = url.trim_end_matches('/').trim_end_matches("/0");
    let isolated_url = format!("{base}/14");
    let client = redis::Client::open(isolated_url.as_str()).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();

    let settings = DistillSettings {
        enabled: true,
        ..Default::default()
    };
    unsafe { std::env::set_var("MEMORY_DISTILL_REDIS_URL", &isolated_url) };
    let q = RedisDistillQueue::new(settings.clone()).unwrap();

    let job_b = new_job(
        "t",
        "w",
        "u",
        "conv_lease_b",
        1,
        vec![],
        "hi",
        "ok",
        None,
        None,
        None,
        true,
    );
    let mut job_a = new_job(
        "t",
        "w",
        "u",
        "conv_lease_a",
        1,
        vec![],
        "hi",
        "ok",
        None,
        None,
        None,
        true,
    );
    job_a.round_id = 2;
    job_a.job_id = format!("{}a", &job_b.job_id[..31]);

    // Enqueue B first, then A: list is [B, A] (left=B, right=A). BRPOPLPUSH pops from RIGHT -> A first.
    q.enqueue_distill_job(&job_b).await.unwrap();
    q.enqueue_distill_job(&job_a).await.unwrap();

    // Simulate live worker `w_other` holding a lease on A.
    let proc_key_prefix = format!("{}:processing", settings.queue_key);
    let lease_a_key = format!("{proc_key_prefix}:lease:{}", job_a.job_id);
    let _: () = redis::cmd("SET")
        .arg(&lease_a_key)
        .arg("w_other")
        .arg("EX")
        .arg(60)
        .query_async(&mut conn)
        .await
        .unwrap();

    // w_me pops A (rightmost), fails lease acquisition, pushes A back to LEFT -> list becomes [A, B].
    let first = q.pop_distill_job(0, Some("w_me")).await.unwrap();
    assert!(
        first.is_none(),
        "popped leased A must be returned to queue, got {first:?}"
    );
    let qlen_after_conflict: i64 = redis::cmd("LLEN")
        .arg(&settings.queue_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        qlen_after_conflict, 2,
        "queue LLEN unchanged: no lost or duplicated A"
    );
    let lrange: Vec<String> = redis::cmd("LRANGE")
        .arg(&settings.queue_key)
        .arg(0)
        .arg(-1)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(lrange.len(), 2);
    let left_job = DistillJob::from_json(lrange[0].as_bytes()).unwrap();
    let right_job = DistillJob::from_json(lrange[1].as_bytes()).unwrap();
    assert_eq!(
        left_job.job_id, job_a.job_id,
        "A moved to LEFT (front of FIFO)"
    );
    assert_eq!(
        right_job.job_id, job_b.job_id,
        "B is on RIGHT (next popped by BRPOPLPUSH)"
    );

    // Next pop retrieves B immediately (no starvation, no re-popping leased A).
    let second = q.pop_distill_job(0, Some("w_me")).await.unwrap();
    assert_eq!(second.map(|j| j.job_id), Some(job_b.job_id.clone()));
    q.ack_distill_job(&job_b, Some("w_me")).await.unwrap();

    // While A is still leased by w_other, w_me must NOT steal A.
    let third = q.pop_distill_job(0, Some("w_me")).await.unwrap();
    assert!(
        third.is_none(),
        "must not acquire A while lease is held by w_other"
    );

    // Once lease is released/expired, A is retrievable exactly once and nothing remains.
    let _: i64 = redis::cmd("DEL")
        .arg(&lease_a_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    let fourth = q.pop_distill_job(0, Some("w_me")).await.unwrap();
    assert_eq!(fourth.map(|j| j.job_id), Some(job_a.job_id.clone()));
    q.ack_distill_job(&job_a, Some("w_me")).await.unwrap();

    let qlen_final: i64 = redis::cmd("LLEN")
        .arg(&settings.queue_key)
        .query_async(&mut conn)
        .await
        .unwrap();
    let proc_final: i64 = redis::cmd("LLEN")
        .arg(format!("{proc_key_prefix}:w_me"))
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(qlen_final, 0);
    assert_eq!(proc_final, 0);
    let _: () = redis::cmd("FLUSHDB").query_async(&mut conn).await.unwrap();
}
