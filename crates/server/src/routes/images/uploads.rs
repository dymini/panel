//! Each Panel archive is one blob. Hold an anonymous file until digest verification
//! so an interrupted push cannot publish a partial object or trigger a deployment.
use super::*;
use axum::response::{IntoResponse, Response};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, OwnedMutexGuard},
};
use tokio_util::io::ReaderStream;

const MAX_PART: u64 = 95_000_000;
const IDLE: Duration = Duration::from_secs(1800);
type Key = (Uuid, Uuid, Uuid); // user, service, session
type Sessions = HashMap<Key, Arc<Mutex<Upload>>>;
// MCP rebuilds the router for each tool invocation.
static SESSIONS: LazyLock<Mutex<Sessions>> = LazyLock::new(Mutex::default);

struct Upload {
    query: PushImageQuery,
    file: File,
    hash: Sha256,
    offset: u64,
    touched: Instant,
}

fn disk(error: std::io::Error) -> ApiError {
    tracing::error!(%error, "cannot stage image upload");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "upload_failed",
        "cannot stage image on panel disk",
    )
}

fn progress(status: StatusCode, (_, service, id): Key, offset: u64) -> Response {
    let mut response = (
        status,
        [
            ("location", format!("/v2/{service}/blobs/uploads/{id}")),
            ("docker-upload-uuid", id.to_string()),
            ("upload-offset", offset.to_string()),
            ("cache-control", "no-store".to_owned()),
        ],
    )
        .into_response();
    if offset > 0 {
        response
            .headers_mut()
            .insert(header::RANGE, format!("0-{}", offset - 1).parse().unwrap());
    }
    response
}

pub(super) async fn start(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(service): Path<Uuid>,
    Query(query): Query<PushImageQuery>,
) -> Result<Response, ApiError> {
    auth.require_write()?;
    push_target(&state, service).await?;
    validate_image_tag(query.tag.as_deref().unwrap_or_default().trim()).map_err(core_error)?;
    parse_compression(query.compression.as_deref().unwrap_or("zstd"))?;
    let key = (auth.id, service, Uuid::new_v4());
    let mut sessions = SESSIONS.lock().await;
    if sessions.len() >= 32 {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_uploads",
            "all image upload slots are busy",
        ));
    }
    sessions.insert(
        key,
        Arc::new(Mutex::new(Upload {
            query,
            file: File::from_std(tempfile::tempfile_in(&state.config.data_dir).map_err(disk)?),
            hash: Sha256::new(),
            offset: 0,
            touched: Instant::now(),
        })),
    );
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(IDLE).await;
            let mut sessions = SESSIONS.lock().await;
            let Some(session) = sessions.get(&key) else {
                break;
            };
            if Arc::strong_count(session) == 1
                && session
                    .try_lock()
                    .is_ok_and(|u| u.touched.elapsed() >= IDLE)
            {
                sessions.remove(&key);
                break;
            }
        }
    });
    Ok(progress(StatusCode::ACCEPTED, key, 0))
}

async fn session(key: Key) -> Result<OwnedMutexGuard<Upload>, ApiError> {
    let sessions = SESSIONS.lock().await;
    let mut upload = sessions
        .get(&key)
        .ok_or_else(|| not_found("image upload not found"))?
        .clone()
        .try_lock_owned()
        .map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "busy",
                "image upload in progress",
            )
        })?;
    upload.touched = Instant::now();
    Ok(upload)
}

pub(super) async fn status(
    auth: AuthUser,
    Path((service, id)): Path<(Uuid, Uuid)>,
) -> Result<Response, ApiError> {
    auth.require_write()?;
    let key = (auth.id, service, id);
    Ok(progress(
        StatusCode::NO_CONTENT,
        key,
        session(key).await?.offset,
    ))
}

fn check_part(headers: &HeaderMap, offset: u64) -> Result<u64, ApiError> {
    let size = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|s| s.to_str().ok()?.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .ok_or_else(|| bad("invalid_length", "positive Content-Length required"))?;
    if size > MAX_PART {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "chunk_too_large",
            "maximum chunk size is 95 MB",
        ));
    }
    let range = format!("{}-{}", offset, offset + size - 1);
    if headers
        .get(header::CONTENT_RANGE)
        .and_then(|s| s.to_str().ok())
        != Some(&range)
    {
        return Err(ApiError::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "invalid_range",
            format!("expected Content-Range {range}"),
        ));
    }
    Ok(size)
}

impl Upload {
    async fn append(&mut self, headers: &HeaderMap, body: Body) -> Result<(), ApiError> {
        let size = check_part(headers, self.offset)?;
        // Discard an interrupted request's uncommitted tail on retry.
        self.file.set_len(self.offset).await.map_err(disk)?;
        self.file
            .seek(std::io::SeekFrom::Start(self.offset))
            .await
            .map_err(disk)?;
        let mut hash = self.hash.clone();
        let mut received = 0;
        let mut stream = body.into_data_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|_| bad("interrupted", "chunk interrupted"))?;
            received += bytes.len() as u64;
            if received > size {
                return Err(bad("invalid_length", "chunk exceeds Content-Length"));
            }
            self.file.write_all(&bytes).await.map_err(disk)?;
            hash.update(&bytes);
        }
        if received != size {
            return Err(bad("invalid_length", "incomplete chunk"));
        }
        self.file.flush().await.map_err(disk)?;
        self.offset += size;
        self.hash = hash;
        self.touched = Instant::now();
        Ok(())
    }
}

pub(super) async fn append(
    auth: AuthUser,
    Path((service, id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    auth.require_write()?;
    let key = (auth.id, service, id);
    let mut upload = session(key).await?;
    tokio::time::timeout(IDLE, upload.append(&headers, body))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "upload_timeout",
                "chunk took longer than 30 minutes",
            )
        })??;
    Ok(progress(StatusCode::ACCEPTED, key, upload.offset))
}

#[derive(Deserialize)]
pub(super) struct Finish {
    digest: String,
}

pub(super) async fn finish(
    state: State<AppState>,
    auth: AuthUser,
    Path((service, id)): Path<(Uuid, Uuid)>,
    Query(finish): Query<Finish>,
) -> Result<(StatusCode, Json<PushedImageResponse>), ApiError> {
    auth.require_write()?;
    let key = (auth.id, service, id);
    let mut upload = session(key).await?;
    let sha = hex::encode(upload.hash.clone().finalize());
    if upload.offset == 0
        || finish.digest != format!("sha256:{sha}")
        || upload
            .query
            .expected_sha256
            .as_ref()
            .is_some_and(|expected| !sha.eq_ignore_ascii_case(expected))
    {
        return Err(bad(
            "checksum_mismatch",
            format!("upload {id} does not match {}", finish.digest),
        ));
    }
    let length = upload.offset;
    upload.file.set_len(length).await.map_err(disk)?;
    upload.file.rewind().await.map_err(disk)?;
    let reader = upload.file.try_clone().await.map_err(disk)?;
    SESSIONS.lock().await.remove(&key);
    let mut query = std::mem::take(&mut upload.query);
    query.expected_sha256 = Some(sha);
    let body = Body::from_stream(ReaderStream::with_capacity(reader, 256 * 1024));
    push_service_image(
        state,
        auth,
        Path(service),
        Query(query),
        HeaderMap::new(),
        body,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn headers(offset: u64, len: u64) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_LENGTH, len.into());
        headers.insert(
            header::CONTENT_RANGE,
            format!("{offset}-{}", offset + len - 1).parse().unwrap(),
        );
        headers
    }

    #[test]
    fn rejects_oversize_and_out_of_order_parts() {
        assert_eq!(check_part(&headers(0, MAX_PART), 0).unwrap(), MAX_PART);
        assert!(check_part(&headers(0, MAX_PART + 1), 0).is_err());
        assert!(check_part(&headers(0, 10), 10).is_err());
        assert!(check_part(&headers(11, 10), 10).is_err());
    }

    #[tokio::test]
    async fn retries_do_not_duplicate_a_partial_chunk() {
        let mut upload = Upload {
            query: PushImageQuery::default(),
            file: File::from_std(tempfile::tempfile().unwrap()),
            hash: Sha256::new(),
            offset: 0,
            touched: Instant::now(),
        };
        upload
            .append(&headers(0, 3), Body::from("abc"))
            .await
            .unwrap();
        assert!(upload
            .append(&headers(3, 5), Body::from("junk"))
            .await
            .is_err());
        let key = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let response = progress(StatusCode::NO_CONTENT, key, upload.offset);
        assert_eq!(response.headers()[header::RANGE], "0-2");
        upload
            .append(&headers(3, 2), Body::from("de"))
            .await
            .unwrap();
        upload.file.rewind().await.unwrap();
        let mut bytes = Vec::new();
        upload.file.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"abcde");
        assert_eq!(upload.hash.finalize(), Sha256::digest(&bytes));
    }
}
