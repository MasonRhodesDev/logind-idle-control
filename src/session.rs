use anyhow::{Context, Result};
use logind_session::{
    is_graphical_type, reject_manager_path, resolve_graphical_session, score_session,
    session_id_from_env, Error, LogindManagerProxy, LogindSessionProxy,
};
use zbus::Connection;
use zbus::OwnedObjectPath;

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub id: String,
    pub path: OwnedObjectPath,
}

pub async fn get_current_session() -> Result<SessionInfo> {
    let connection = Connection::system()
        .await
        .context("Failed to connect to system D-Bus")?;

    let session = find_graphical_session(&connection)
        .await
        .context("Failed to resolve graphical logind session")?;

    tracing::debug!(
        "Detected graphical session: id={}, path={}",
        session.id,
        session.path
    );

    Ok(session)
}

async fn find_graphical_session(connection: &Connection) -> Result<SessionInfo, Error> {
    let manager = LogindManagerProxy::new(connection).await?;

    if let Some(named) = session_named_in_env(&manager).await? {
        let session_type = session_proxy(connection, &named.path)
            .await?
            .session_type()
            .await?;
        return if is_graphical_type(&session_type) {
            Ok(named)
        } else {
            Err(Error::NotGraphical { session_type })
        };
    }

    match resolve_graphical_session(connection).await {
        Ok(session) => Ok(SessionInfo {
            id: session.id().to_owned(),
            path: session.path().clone(),
        }),
        Err(text_session @ Error::NotGraphical { .. }) => {
            best_graphical_session(connection, &manager)
                .await?
                .ok_or(text_session)
        }
        Err(error) => Err(error),
    }
}

async fn session_named_in_env(
    manager: &LogindManagerProxy<'_>,
) -> Result<Option<SessionInfo>, Error> {
    let Ok(id) = session_id_from_env() else {
        return Ok(None);
    };
    let Ok(path) = manager.get_session(&id).await else {
        return Ok(None);
    };
    reject_manager_path(&path)?;
    Ok(Some(SessionInfo { id, path }))
}

async fn best_graphical_session(
    connection: &Connection,
    manager: &LogindManagerProxy<'_>,
) -> Result<Option<SessionInfo>, Error> {
    let uid = nix::unistd::getuid().as_raw();
    let mut best: Option<(i32, SessionInfo)> = None;
    for (id, owner, _user, _seat, path) in manager.list_sessions().await? {
        if owner != uid {
            continue;
        }
        let Ok(score) = graphical_score(connection, &path).await else {
            continue;
        };
        if score > best.as_ref().map(|(highest, _)| *highest) {
            best = score.map(|score| (score, SessionInfo { id, path }));
        }
    }
    Ok(best.map(|(_, session)| session))
}

async fn graphical_score(
    connection: &Connection,
    path: &OwnedObjectPath,
) -> Result<Option<i32>, Error> {
    let session = session_proxy(connection, path).await?;
    let session_type = session.session_type().await?;
    if !is_graphical_type(&session_type) {
        return Ok(None);
    }
    Ok(Some(score_session(
        &session.class().await?,
        &session_type,
        &session.state().await?,
    )))
}

async fn session_proxy<'a>(
    connection: &'a Connection,
    path: &OwnedObjectPath,
) -> Result<LogindSessionProxy<'a>, Error> {
    Ok(LogindSessionProxy::builder(connection)
        .path(path.clone())
        .build()
        .await?)
}
