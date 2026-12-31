use crate::{context::AppContext, error::AppResult};

use super::{
    fetch::{FetchOptions, fetch},
    pull::{PullOptions, pull, resolve_sound_only},
};

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub fetch: FetchOptions,
    pub pull: PullOptions,
}

pub async fn sync(ctx: &AppContext, opts: SyncOptions) -> AppResult<()> {
    resolve_sound_only(ctx, &opts.pull)?;
    let _ = ctx.config.parsed_filename_style()?;
    fetch(ctx, opts.fetch).await?;
    pull(ctx, opts.pull).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        api::BiliClientConfig,
        config::{Config, Workspace},
        db::Db,
        error::ExitKind,
        muxer::test_support::MockMuxer,
    };

    #[tokio::test]
    async fn sync_eagerly_rejects_invalid_config_filename_style_before_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path().to_path_buf());
        ws.ensure_dirs().unwrap();
        let ctx = AppContext::for_test(
            ws,
            Config {
                filename_style: Some("bogus".to_owned()),
                ..Default::default()
            },
            Db::open_in_memory().await.unwrap(),
            Arc::new(MockMuxer::succeeding()),
            BiliClientConfig::default(),
        );
        let err = sync(&ctx, SyncOptions::default()).await.unwrap_err();
        assert_eq!(err.kind(), ExitKind::Usage);
        assert!(
            err.to_string().contains("Invalid filename style"),
            "unexpected error: {err}"
        );
    }
}
