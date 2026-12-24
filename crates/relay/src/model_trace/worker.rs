//! Only bundled code can run in the service. Downloaded JS runs in a fresh
//! QuickJS subprocess with bounded pipes, no inherited environment and a deadline.
use super::*;
use std::{io::Read, process::Stdio};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Serialize, Deserialize)]
enum Task {
    Verify,
    Questions,
    Score { model: String, answers: Vec<Answer> },
}

const MAX_INPUT: u64 = 40 * 1024 * 1024;
const MAX_OUTPUT: u64 = 32 * 1024;

#[doc(hidden)]
pub fn run_worker() -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input)?;
    if input.len() as u64 > MAX_INPUT {
        return Err(incompatible());
    }
    let (sources, task): (Sources, Task) = serde_json::from_slice(&input)?;
    let bundle = Bundle::parse(sources)?;
    let out = std::io::stdout().lock();
    match task {
        Task::Verify => {
            verify_samples(&bundle)?;
            serde_json::to_writer(out, &())?;
        }
        Task::Questions => serde_json::to_writer(out, &challenges(&bundle.sources)?)?,
        Task::Score { model, answers } => {
            let result = score(&bundle.sources, &model, &answers)?;
            serde_json::to_writer(out, &bundle.validate_score(result)?)?;
        }
    }
    Ok(())
}

impl Bundle {
    async fn isolated<T: serde::de::DeserializeOwned>(self: &Arc<Self>, task: Task) -> Result<T> {
        let bundle = self.clone();
        let data =
            tokio::task::spawn_blocking(move || serde_json::to_vec(&(&bundle.sources, task)))
                .await
                .map_err(|_| engine_error())??;
        if data.len() as u64 > MAX_INPUT {
            return Err(incompatible());
        }
        let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
        cmd.arg("model-trace-worker")
            .env_clear()
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        crate::platform::hide(&mut cmd);
        let execute = async {
            let mut child = cmd.spawn()?;
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = child.stdout.take().unwrap().take(MAX_OUTPUT + 1);
            stdin.write_all(&data).await?;
            drop(stdin);
            let mut output = Vec::new();
            stdout.read_to_end(&mut output).await?;
            if output.len() as u64 > MAX_OUTPUT || !child.wait().await?.success() {
                return Err(engine_error());
            }
            Ok(serde_json::from_slice(&output)?)
        };
        tokio::time::timeout(Duration::from_secs(45), execute)
            .await
            .map_err(|_| engine_error())?
    }

    pub(crate) async fn verify(self: &Arc<Self>) -> Result<()> {
        self.isolated(Task::Verify)
            .await
            .map_err(|_| incompatible())
    }
    pub(crate) async fn questions(self: &Arc<Self>) -> Result<[Challenge; 3]> {
        if Arc::ptr_eq(self, &BUILTIN) {
            return tokio::task::spawn_blocking(|| challenges(&BUILTIN.sources))
                .await
                .map_err(|_| engine_error())?;
        }
        validate_questions(self.isolated(Task::Questions).await?)
    }
    pub(crate) async fn classify(
        self: &Arc<Self>,
        model: String,
        answers: Vec<Answer>,
    ) -> Result<Score> {
        let result = if Arc::ptr_eq(self, &BUILTIN) {
            tokio::task::spawn_blocking(move || score(&BUILTIN.sources, &model, &answers))
                .await
                .map_err(|_| engine_error())??
        } else {
            self.isolated(Task::Score { model, answers }).await?
        };
        self.validate_score(result)
    }
}
