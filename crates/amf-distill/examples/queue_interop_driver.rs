use amf_distill::DistillQueue;
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let settings = amf_distill::DistillSettings::from_env();
    let q = amf_distill::RedisDistillQueue::new(settings.clone())?;
    match cmd {
        "enqueue" => {
            let job = amf_distill::DistillJob::from_json(args[1].as_bytes())?;
            let res = q.enqueue_distill_job(&job).await?;
            println!("{}", serde_json::to_string(&res)?);
        }
        "pop" => {
            let wid = args.get(1).map(String::as_str);
            let timeout_s = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
            match q.pop_distill_job(timeout_s, wid).await? {
                Some(job) => println!("{}", serde_json::to_string(&job)?),
                None => println!("null"),
            }
        }
        "ack" => {
            let job = amf_distill::DistillJob::from_json(args[1].as_bytes())?;
            let wid = args.get(2).map(String::as_str);
            let n = q.ack_distill_job(&job, wid).await?;
            println!("{n}");
        }
        "heartbeat" => {
            let wid = args.get(2).map(String::as_str);
            let ok = q.heartbeat_distill_job(&args[1], wid).await?;
            println!("{ok}");
        }
        "requeue" => {
            let job = amf_distill::DistillJob::from_json(args[1].as_bytes())?;
            let wid = args.get(2).map(String::as_str);
            q.requeue_with_backoff(&job, "boom", wid).await?;
            println!("ok");
        }
        "dlq" => {
            let job = amf_distill::DistillJob::from_json(args[1].as_bytes())?;
            let wid = args.get(2).map(String::as_str);
            q.dead_letter_job(&job, &args.get(3).cloned().unwrap_or_default(), wid)
                .await?;
            println!("ok");
        }
        "recover" => {
            let wid = args.get(1).map(String::as_str);
            let n = q.recover_processing_jobs(1000, wid).await?;
            println!("{n}");
        }
        _ => anyhow::bail!("unknown command: {cmd}"),
    }
    Ok(())
}
