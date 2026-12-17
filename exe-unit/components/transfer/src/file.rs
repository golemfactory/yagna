use crate::archive::ArchiveFormat;
use crate::archive::{archive, extract};
use crate::error::Error;
use crate::traverse::PathTraverse;
use crate::{abortable_sink, abortable_stream, UrlExt};
use crate::{TransferContext, TransferData, TransferProvider, TransferSink, TransferStream};
use futures::future::{ready, LocalBoxFuture};
use futures::{FutureExt, SinkExt, StreamExt, TryFutureExt};
use std::any::Any;
use std::convert::TryFrom;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, SeekFrom};
use tokio::task::spawn_local;
use url::Url;

#[derive(Default)]
pub struct FileTransferProvider;

pub(crate) struct GuardedFileTransferProvider {
    keep_alive: Option<Rc<dyn Any>>,
}

impl GuardedFileTransferProvider {
    pub(crate) fn new(resource: Rc<dyn Any>) -> Self {
        Self {
            keep_alive: Some(resource),
        }
    }
}

#[derive(Default)]
pub struct DirTransferProvider;

pub const DEFAULT_CHUNK_SIZE: usize = 40 * 1024;

impl TransferProvider<TransferData, Error> for FileTransferProvider {
    fn schemes(&self) -> Vec<&'static str> {
        vec!["file"]
    }

    fn source(&self, url: &Url, ctx: &TransferContext) -> TransferStream<TransferData, Error> {
        let (stream, tx, abort_reg) = TransferStream::<TransferData, Error>::create(1);
        let mut txc = tx.clone();
        let url = url.clone();
        let state = ctx.state.clone();

        spawn_local(async move {
            let fut = async move {
                let mut file = File::open(extract_file_url(&url)).await?;
                if let Ok(metadata) = file.metadata().await {
                    state.set_size(Some(metadata.len()));
                }
                file.seek(SeekFrom::Start(state.offset())).await?;
                let meta = file.metadata().await?;

                let mut reader = BufReader::with_capacity(DEFAULT_CHUNK_SIZE, file);
                let mut buf: [u8; DEFAULT_CHUNK_SIZE] = [0; DEFAULT_CHUNK_SIZE];
                let mut remaining = meta.len() - state.offset();

                loop {
                    // read_exact returns EOF if there are less than DEFAULT_CHUNK_SIZE bytes to read
                    let vec = if remaining >= DEFAULT_CHUNK_SIZE as u64 {
                        let count = reader.read_exact(&mut buf).await?;
                        buf[..count].to_vec()
                    } else {
                        let mut vec = Vec::with_capacity(remaining as usize);
                        reader.read_to_end(&mut vec).await?;
                        vec
                    };
                    if vec.is_empty() {
                        break;
                    }

                    remaining -= vec.len() as u64;
                    txc.send(Ok(TransferData::from(vec))).await?;
                }

                Ok(())
            };

            abortable_stream(fut, abort_reg, tx).await
        });

        stream
    }

    fn destination(&self, url: &Url, ctx: &TransferContext) -> TransferSink<TransferData, Error> {
        file_destination(url, ctx, None)
    }

    fn prepare_destination<'a>(
        &self,
        url: &Url,
        ctx: &TransferContext,
    ) -> LocalBoxFuture<'a, Result<(), Error>> {
        prepare_file_destination(url, ctx)
    }
}

impl TransferProvider<TransferData, Error> for GuardedFileTransferProvider {
    fn schemes(&self) -> Vec<&'static str> {
        vec!["file"]
    }

    fn source(&self, url: &Url, ctx: &TransferContext) -> TransferStream<TransferData, Error> {
        FileTransferProvider.source(url, ctx)
    }

    fn destination(&self, url: &Url, ctx: &TransferContext) -> TransferSink<TransferData, Error> {
        file_destination(url, ctx, self.keep_alive.clone())
    }

    fn prepare_destination<'a>(
        &self,
        url: &Url,
        ctx: &TransferContext,
    ) -> LocalBoxFuture<'a, Result<(), Error>> {
        prepare_file_destination(url, ctx)
    }
}

fn file_destination(
    url: &Url,
    ctx: &TransferContext,
    keep_alive: Option<Rc<dyn Any>>,
) -> TransferSink<TransferData, Error> {
    let (sink, mut rx, res_tx) = TransferSink::<TransferData, Error>::create(1);
    let path = PathBuf::from(extract_file_url(url));
    let path_c = path.clone();
    let state = ctx.state.clone();

    spawn_local(async move {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let fut = async move {
            log::debug!("Transferring to file: {}", path.display());

            let offset = state.offset();
            let mut file = if offset == 0 {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&path)
                    .await?
            } else {
                let mut file = OpenOptions::new().write(true).open(&path).await?;
                file.seek(SeekFrom::Start(offset)).await?;
                file
            };

            while let Some(result) = rx.next().await {
                let data = result?;
                let bytes = data.as_ref();
                if bytes.is_empty() {
                    break;
                }

                file.write_all(bytes).await?;
                state.set_offset(state.offset() + bytes.len() as u64);
            }
            file.flush().await?;
            file.sync_all().await?;

            Ok::<(), Error>(())
        }
        .map_err(|error| {
            log::error!("Error writing to file [{}]: {}", path_c.display(), error);
            error
        });

        let result = abortable_sink(fut, res_tx).await;
        drop(keep_alive);
        result
    });

    sink
}

fn prepare_file_destination<'a>(
    url: &Url,
    ctx: &TransferContext,
) -> LocalBoxFuture<'a, Result<(), Error>> {
    let path = PathBuf::from(extract_file_url(url));
    let state = ctx.state.clone();
    async move {
        state.set_offset(match tokio::fs::metadata(path).await {
            Ok(meta) => meta.len(),
            _ => 0,
        });

        Ok(())
    }
    .boxed_local()
}

impl TransferProvider<TransferData, Error> for DirTransferProvider {
    fn schemes(&self) -> Vec<&'static str> {
        vec!["file"]
    }

    fn source(&self, url: &Url, ctx: &TransferContext) -> TransferStream<TransferData, Error> {
        let dir = Path::new(&extract_file_url(url)).to_owned();
        let args = ctx.args.clone();
        log::debug!("Transfer source directory: {}", dir.display());

        let (stream, tx, abort_reg) = TransferStream::<TransferData, Error>::create(1);
        let txc = tx.clone();

        spawn_local(async move {
            let fut = async move {
                let format = ArchiveFormat::try_from(&args)?;
                let path_iter = args.traverse(&dir)?;

                let (evt_tx, mut evt_rx) = futures::channel::mpsc::channel(1);
                spawn_local(async move {
                    while let Some(evt) = evt_rx.next().await {
                        log::debug!("Compress: {:?}", evt);
                    }
                });

                archive(path_iter, dir, format, evt_tx)
                    .await
                    .forward(tx.sink_map_err(Error::from).with(|b| ready(Ok(Ok(b)))))
                    .await
            };

            abortable_stream(fut, abort_reg, txc).await
        });

        stream
    }

    fn destination(&self, url: &Url, ctx: &TransferContext) -> TransferSink<TransferData, Error> {
        let dir = Path::new(&extract_file_url(url)).to_owned();
        let args = ctx.args.clone();
        log::debug!("Transfer destination directory: {}", dir.display());

        let (sink, rx, res_tx) = TransferSink::<TransferData, Error>::create(1);

        spawn_local(async move {
            let fut = async move {
                let format = ArchiveFormat::try_from(&args)?;

                let (evt_tx, mut evt_rx) = futures::channel::mpsc::channel(1);
                spawn_local(async move {
                    while let Some(evt) = evt_rx.next().await {
                        log::debug!("Extract: {:?}", evt);
                    }
                });

                extract(rx, dir, format, evt_tx).await?;
                Ok::<(), Error>(())
            };

            abortable_sink(fut, res_tx).await
        });

        sink
    }
}

pub(crate) fn extract_file_url(url: &Url) -> String {
    #[allow(unused_mut)]
    let mut path = url.path_decoded();
    // On Windows, Rust implementation of Url::parse() adds a third '/' after the 'file://' indicator,
    // thus making .path_decoded() method unusable for the purposes of file creation (because File::create() will not accept that),
    // and therefore - Url hardly usable for carrying absolute file paths...
    #[cfg(windows)]
    {
        if path.starts_with('/') {
            path.remove(0);
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use crate::file::extract_file_url;
    use crate::{transfer, TransferContext, TransferData, TransferProvider};
    use futures::stream;
    use std::str::FromStr;
    use test_case::test_case;
    use url::Url;

    #[cfg(unix)]
    #[test_case("file:///home/csharp/file.ext", "/home/csharp/file.ext" ; "Decodes path from URL")]
    #[test_case("file:///home/c%23/file.ext", "/home/c#/file.ext" ; "Decodes path with non ASCII char from URL")]
    fn extract_file_url_test(url: &str, path: &str) {
        let url = Url::from_str(url).unwrap();
        assert_eq!(path, extract_file_url(&url));
    }

    #[cfg(windows)]
    #[test_case("file://C:/csharp/file.ext", "C:/csharp/file.ext" ; "Decodes path from URL")]
    #[test_case("file://C:/c%23/file.ext", "C:/c#/file.ext" ; "Decodes path with non ASCII char from URL")]
    #[test_case("file:///C:/c%23/file.ext", "C:/c#/file.ext" ; "Decodes path with non ASCII char and third '/' from URL")]
    fn extract_file_url_test(url: &str, path: &str) {
        let url = Url::from_str(url).unwrap();
        assert_eq!(path, extract_file_url(&url));
    }

    #[actix_rt::test]
    async fn existing_partial_initializes_restart_resume_offset() {
        let dir = tempfile::Builder::new()
            .prefix("file-resume-offset")
            .tempdir()
            .unwrap();
        let path = dir.path().join("image.partial");
        tokio::fs::write(&path, b"existing partial").await.unwrap();
        let url = Url::from_file_path(&path).unwrap();
        let ctx = TransferContext::default();
        let provider = super::FileTransferProvider::default();

        provider.prepare_destination(&url, &ctx).await.unwrap();

        assert_eq!(ctx.state.offset(), b"existing partial".len() as u64);
    }

    #[actix_rt::test]
    async fn zero_offset_destination_truncates_existing_partial() {
        let dir = tempfile::Builder::new()
            .prefix("file-restart-zero")
            .tempdir()
            .unwrap();
        let path = dir.path().join("image.partial");
        tokio::fs::write(&path, b"old partial contents")
            .await
            .unwrap();
        let url = Url::from_file_path(&path).unwrap();
        let ctx = TransferContext::default();
        let provider = super::FileTransferProvider::default();
        let stream = stream::iter(vec![Ok(TransferData::from(b"new".to_vec()))]);

        transfer(stream, provider.destination(&url, &ctx))
            .await
            .unwrap();

        assert_eq!(tokio::fs::read(path).await.unwrap(), b"new");
    }
}
