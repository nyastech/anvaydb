//! The options for backups, of `anvaydb serve`, `backup` and `restore`.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use anvay_backup::{Keys, Places, Urls};
use clap::Args;
use tokio::task::spawn_blocking;

use crate::embedding_options::key;

#[derive(Args)]
pub struct PlaceOptions {
    /// Where checkpoints are kept: `file:///folder` or `s3://bucket/prefix`. They have all
    /// that the store has. The keys of a bucket come only from the environment, as in
    /// `ANVAY_BACKUP_S3_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY` and `_REGION`, with
    /// `_SESSION_TOKEN` and `_ENDPOINT` if needed. In place of the keys and the token,
    /// `_KEYS_FILE` can name a file that has them as AWS writes them in JSON. It is read again
    /// for each request, so replace it before they end.
    #[arg(long = "backup-url", env = "ANVAY_BACKUP_URL")]
    backup: Option<String>,
    /// Where every erasure and change of access is stored, so that no restore undoes it.
    /// Its keys start with `ANVAY_LEDGER_S3_`.
    #[arg(long = "ledger-url", env = "ANVAY_LEDGER_URL")]
    ledger: Option<String>,
    /// Where it is stored how far the ledger goes. Keep it apart from the other two, with
    /// other keys, which start with `ANVAY_MARK_S3_`.
    #[arg(long = "mark-url", env = "ANVAY_MARK_URL")]
    mark: Option<String>,
}

fn keys(prefix: &str) -> Result<Keys, String> {
    let key = |name| key(&format!("{prefix}_S3_{name}"));
    Ok(Keys {
        id: key("ACCESS_KEY_ID")?,
        secret: key("SECRET_ACCESS_KEY")?,
        token: key("SESSION_TOKEN")?,
        file: key("KEYS_FILE")?.map(Into::into),
        region: key("REGION")?,
        endpoint: key("ENDPOINT")?,
    })
}

impl PlaceOptions {
    /// The places, if any are configured. They are not contacted yet.
    pub async fn places(self, data_dir: &Path) -> Result<Option<Arc<Places>>, Box<dyn Error>> {
        let address = |url: Option<String>, prefix| {
            url.map(|url| Ok::<_, String>((url, keys(prefix)?))).transpose()
        };
        let urls = Urls {
            backup: address(self.backup, "ANVAY_BACKUP")?,
            ledger: address(self.ledger, "ANVAY_LEDGER")?,
            mark: address(self.mark, "ANVAY_MARK")?,
        };
        let data_dir = data_dir.to_owned();
        // Looking for links waits for the disks.
        let places = spawn_blocking(move || Places::new(urls, &data_dir)).await??;
        Ok(places.map(Arc::new))
    }

    /// The places, for a command that needs all of them.
    pub async fn all(self, data_dir: &Path) -> Result<Arc<Places>, Box<dyn Error>> {
        let places = self.places(data_dir).await?.filter(|places| places.has_backup());
        places.ok_or_else(|| "this needs --backup-url, --ledger-url and --mark-url".into())
    }
}
