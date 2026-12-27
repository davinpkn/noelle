//! One TDS session: prelogin, TLS, login, then a request loop.

use std::sync::Arc;

use anyhow::{Context, bail};
use noelle_engine::{
    BatchOutcome, Engine, EngineError, InfoMessage, OutputParameter, ProcedureArgument, Session,
};
use noelle_tds::login7::Login7;
use noelle_tds::packet::{Message, MessageStream, PacketType, Status};
use noelle_tds::prelogin::{self, PreloginRequest, TDS_VERSION_7_4};
use noelle_tds::rpc::{self, RpcParameter, RpcRequest, RpcTarget, proc_id};
use noelle_tds::tls::PreloginFramed;
use noelle_tds::token::{DoneStatus, ServerMessage, TokenWriter, token_id};
use noelle_tds::types::COLLATION_LATIN1_CI_AS;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::server::{self, Shared};

/// First byte of a TLS handshake record. A TDS packet starts with its type
/// instead, so this distinguishes TDS 8.0 strict from TDS 7.x at accept time.
const TLS_HANDSHAKE_RECORD: u8 = 0x16;

/// Drives one connection to completion.
pub(crate) async fn handle(stream: TcpStream, shared: Arc<Shared>) -> anyhow::Result<()> {
    let peer = stream.peer_addr().ok();
    let mut first = [0_u8; 1];
    let read = stream
        .peek(&mut first)
        .await
        .context("failed to peek the first byte")?;
    if read == 1 && first[0] == TLS_HANDSHAKE_RECORD {
        // TDS 8.0 strict: the client starts TLS before sending anything, so
        // PRELOGIN and LOGIN7 arrive inside the TLS stream and there is no
        // second handshake to negotiate.
        debug!(?peer, "TDS 8.0 strict: TLS starts before PRELOGIN");
        let acceptor = server::acceptor(&shared.tls);
        let tls = acceptor
            .accept(stream)
            .await
            .context("TLS handshake failed (TDS 8.0 strict)")?;
        let mut messages = MessageStream::new(tls);
        let request = read_prelogin(&mut messages, peer).await?;
        if request.encryption.encrypts_session() {
            debug!(
                ?peer,
                "TDS 8.0 client requested encryption inside TLS; the stream is already encrypted"
            );
        }
        return run_session(messages, shared, peer).await;
    }

    let mut messages = MessageStream::new(stream);
    let request = read_prelogin(&mut messages, peer).await?;

    if request.encryption != prelogin::Encryption::NotSupported {
        let framed = PreloginFramed::new(messages.into_inner());
        let acceptor = server::acceptor(&shared.tls);
        let mut tls = acceptor
            .accept(framed)
            .await
            .context("TLS handshake failed")?;
        // Handshake finished: TDS packets now travel as ordinary TLS records.
        tls.get_mut().0.set_passthrough();
        let mut encrypted = MessageStream::new(tls);
        if request.encryption == prelogin::Encryption::Off {
            // TDS 7.x ENCRYPT_OFF protects LOGIN7 only. The driver switches
            // back to plain TDS before reading LOGINACK, without close_notify.
            let login = read_login(&mut encrypted).await?;
            let (framed, _) = encrypted.into_inner().into_inner();
            return serve_login(MessageStream::new(framed.into_inner()), shared, peer, login).await;
        }
        run_session(encrypted, shared, peer).await
    } else {
        debug!(?peer, "session is unencrypted (client asked for no TLS)");
        run_session(MessageStream::new(messages.into_inner()), shared, peer).await
    }
}

/// Reads PRELOGIN, parses it and answers it. Shared by the 7.x path (where
/// the response may trigger a nested TLS handshake) and the 8.0 strict path.
async fn read_prelogin<S>(
    messages: &mut MessageStream<S>,
    peer: Option<std::net::SocketAddr>,
) -> anyhow::Result<PreloginRequest>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let prelogin_message = messages
        .read_typed_message()
        .await?
        .context("client closed before PRELOGIN")?;
    if prelogin_message.packet_type != PacketType::Prelogin {
        bail!("expected PRELOGIN, got {:?}", prelogin_message.packet_type);
    }
    let request =
        PreloginRequest::parse(&prelogin_message.payload).context("malformed PRELOGIN payload")?;
    debug!(
        ?peer,
        encryption = ?request.encryption,
        version = ?request.version,
        mars = request.mars,
        "prelogin"
    );

    let response = prelogin::encode_response(request.encryption);
    messages
        .write_typed_message(PacketType::Reply, &response)
        .await?;
    Ok(request)
}

async fn run_session<S>(
    mut messages: MessageStream<S>,
    shared: Arc<Shared>,
    peer: Option<std::net::SocketAddr>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let login = read_login(&mut messages).await?;
    serve_login(messages, shared, peer, login).await
}

async fn read_login<S: AsyncRead + Unpin>(
    messages: &mut MessageStream<S>,
) -> anyhow::Result<Login7> {
    let login_message = messages
        .read_typed_message()
        .await?
        .context("client closed before LOGIN7")?;
    if login_message.packet_type != PacketType::Login7 {
        bail!("expected LOGIN7, got {:?}", login_message.packet_type);
    }
    Login7::parse(&login_message.payload).context("malformed LOGIN7 payload")
}

async fn serve_login<S: AsyncRead + AsyncWrite + Unpin>(
    mut messages: MessageStream<S>,
    shared: Arc<Shared>,
    peer: Option<std::net::SocketAddr>,
    login: Login7,
) -> anyhow::Result<()> {
    info!(
        ?peer,
        user = %login.user_name,
        database = %login.requested_database(),
        application = %login.application_name,
        tds_version = format!("0x{:08X}", login.tds_version),
        "login"
    );

    if login.options.integrated_security() {
        return refuse_login(&mut messages, "Integrated authentication is not supported.").await;
    }

    let database = login.requested_database().to_owned();
    let session = Session::new(database.clone(), login.user_name.clone());
    let activity = noelle_engine::activity::SessionGuard::new(
        session.id,
        i32::try_from(session.id).unwrap_or(i32::MAX),
        noelle_engine::catalog::metadata::database_id(&database),
        &login.application_name,
    );
    let mut client = Client {
        messages,
        shared,
        session,
        pending: None,
        _activity: activity,
    };

    let packet_size = if login.packet_size == 0 {
        noelle_tds::packet::DEFAULT_PACKET_SIZE
    } else {
        u16::try_from(login.packet_size).unwrap_or(noelle_tds::packet::DEFAULT_PACKET_SIZE)
    };
    client
        .send_login_ack(&database, packet_size, login.options.feature_ext())
        .await?;

    // Whatever ends the connection, the session's transaction is rolled back
    // and its temp tables are dropped before the writer gate is released.
    let result = client.run(peer).await;
    let shared = Arc::clone(&client.shared);
    shared.engine.close_session(&mut client.session);
    result
}

struct Client<S> {
    messages: MessageStream<S>,
    shared: Arc<Shared>,
    session: Session,
    /// A request read while `WAITFOR` was waiting for attention.
    pending: Option<Message>,
    /// Keeps this connection visible in `sys.dm_exec_sessions`.
    _activity: noelle_engine::activity::SessionGuard,
}

impl<S> Client<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn run(&mut self, peer: Option<std::net::SocketAddr>) -> anyhow::Result<()> {
        loop {
            let message = match self.pending.take() {
                Some(message) => message,
                None => match self.messages.read_typed_message().await {
                    Ok(Some(message)) => message,
                    Ok(None) => return Ok(()),
                    Err(error) => {
                        warn!(?peer, %error, "read failed");
                        return Err(error.into());
                    }
                },
            };

            self.handle_message(message).await?;
        }
    }

    async fn handle_message(&mut self, message: Message) -> anyhow::Result<()> {
        if message.status.contains(Status::RESET_CONNECTION) {
            let skip_tran = message.status.contains(Status::RESET_CONNECTION_SKIP_TRAN);
            self.shared
                .engine
                .reset_session(&mut self.session, skip_tran);
        }
        match message.packet_type {
            PacketType::SqlBatch => {
                let sql = decode_sql_batch(&message.payload);
                debug!(sql = %truncate(&sql, 500), "SQL batch");
                self.execute_batch(&sql).await?;
            }
            PacketType::Rpc => {
                let request = rpc::parse(&message.payload).context("malformed RPC request")?;
                debug!(target = ?request.target, "RPC request");
                self.execute_rpc(request).await?;
            }
            PacketType::Attention => {
                debug!("client sent ATTENTION");
                self.send_attention().await?;
            }
            PacketType::TransactionManager => {
                let operation = noelle_tds::transaction::parse(&message.payload)
                    .context("malformed transaction manager request")?;
                debug!(?operation, "transaction manager request");
                self.execute_transaction(operation).await?;
            }
            other => {
                self.send_engine_error(&EngineError::unsupported(
                    format!("TDS packet type {other:?}"),
                    1,
                ))
                .await?;
            }
        }
        Ok(())
    }

    async fn send_attention(&mut self) -> anyhow::Result<()> {
        // A client that cancels a statement first receives the (discarded)
        // completion of that statement, then the attention acknowledgement as
        // a separate message. Sending only the acknowledgement makes tedious
        // wait for a second message until its cancel timer expires.
        let mut cancelled = TokenWriter::new();
        cancelled.done(token_id::DONE, DoneStatus::empty(), 0, 0);
        self.messages
            .write_typed_message(PacketType::Reply, &cancelled.into_inner())
            .await?;
        let mut tokens = TokenWriter::new();
        tokens.done_result(DoneStatus::ATTENTION, 0);
        self.messages
            .write_typed_message(PacketType::Reply, &tokens.into_inner())
            .await?;
        Ok(())
    }

    /// Runs one statement text, taking the async `WAITFOR` path when the batch
    /// is exactly a delay. The blocking engine path is used for everything
    /// else.
    async fn execute_text(&mut self, sql: &str, is_rpc: bool) -> anyhow::Result<()> {
        if let Some(delay) = waitfor_delay(sql) {
            return self.wait_for(sql, delay, is_rpc).await;
        }
        // Run every batch where ATTENTION can still be answered: a client that
        // cancels a long query must not wait for it to finish first.
        return self.execute_cancellable(sql, is_rpc).await;
        #[allow(unreachable_code)]
        let started = std::time::Instant::now();
        // A transaction lock wait blocks the calling thread. Running the
        // engine on Tokio's blocking pool keeps the runtime's I/O driver
        // polling, so the session that would release the lock can still send
        // its next request.
        let outcome = if is_rpc {
            tokio::task::block_in_place(|| {
                self.shared
                    .engine
                    .execute_dynamic_batch(&mut self.session, sql)
            })
        } else {
            tokio::task::block_in_place(|| self.shared.engine.execute(&mut self.session, sql))
        };
        log_if_slow(started, sql, outcome.error.as_ref());
        self.send_outcome(&outcome, is_rpc).await
    }

    /// Runs a batch on a blocking thread while the session keeps reading
    /// packets, so ATTENTION ends a long `WAITFOR` without waiting for it.
    async fn execute_cancellable(&mut self, sql: &str, is_rpc: bool) -> anyhow::Result<()> {
        let key = self.session.id;
        // The real session goes to the worker; the cheap placeholder keeps the
        // connection usable while it runs without cloning large temp tables.
        let mut placeholder =
            Session::new(self.session.database.clone(), self.session.login.clone());
        placeholder.id = key;
        let mut session = std::mem::replace(&mut self.session, placeholder);
        // An ATTENTION or KILL aimed at an earlier request must not end this
        // one: a request that finished before reaching a `WAITFOR` leaves its
        // kill flag behind.
        noelle_engine::activity::clear_cancelled(key);
        let _ = noelle_engine::activity::take_killed(key);
        let shared = self.shared.clone();
        let statement = sql.to_owned();
        let mut worker = tokio::task::spawn_blocking(move || {
            let outcome = if is_rpc {
                shared
                    .engine
                    .execute_dynamic_batch(&mut session, &statement)
            } else {
                shared.engine.execute(&mut session, &statement)
            };
            (session, outcome)
        });
        loop {
            tokio::select! {
                joined = &mut worker => {
                    let (session, outcome) = joined?;
                    self.session = session;
                    return self.send_outcome(&outcome, is_rpc).await;
                }
                message = self.messages.read_typed_message() => {
                    match message? {
                        Some(message) if message.packet_type == PacketType::Attention => {
                            noelle_engine::activity::cancel_session(key);
                            noelle_engine::activity::kill_session(key);
                            self.send_attention().await?;
                            if let Ok((session, _)) = worker.await {
                                self.session = session;
                            }
                            return Ok(());
                        }
                        Some(message) => {
                            // A pipelining client sent its next request; keep
                            // it for the loop like the other wait paths do.
                            self.pending = Some(message);
                        }
                        None => {
                            noelle_engine::activity::cancel_session(key);
                            noelle_engine::activity::kill_session(key);
                            if let Ok((session, _)) = worker.await {
                                self.session = session;
                            }
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    /// Waits for `delay`, answering ATTENTION immediately. A request that
    /// arrives while waiting (a pipelining client) is kept for the loop.
    async fn wait_for(
        &mut self,
        sql: &str,
        delay: std::time::Duration,
        is_rpc: bool,
    ) -> anyhow::Result<()> {
        let database_id = noelle_engine::catalog::metadata::database_id(&self.session.database);
        let _activity = noelle_engine::activity::ActiveGuard::new(
            self.session.id,
            i32::try_from(self.session.id).unwrap_or(i32::MAX),
            database_id,
            "WAITFOR",
            sql,
        );
        let message = {
            let sleep = tokio::time::sleep(delay);
            tokio::pin!(sleep);
            tokio::select! {
                () = &mut sleep => None,
                message = self.messages.read_typed_message() => message?,
            }
        };
        match message {
            Some(message) if message.packet_type == PacketType::Attention => {
                debug!("attention received while waiting");
                self.send_attention().await?;
                debug!("attention acknowledged");
            }
            Some(message) => {
                self.pending = Some(message);
                self.send_outcome(&BatchOutcome::default(), is_rpc).await?;
            }
            None => {
                self.send_outcome(&BatchOutcome::default(), is_rpc).await?;
            }
        }
        Ok(())
    }

    async fn send_login_ack(
        &mut self,
        database: &str,
        packet_size: u16,
        feature_ext: bool,
    ) -> anyhow::Result<()> {
        let mut tokens = TokenWriter::with_capacity(256);
        tokens.login_ack(TDS_VERSION_7_4, "noelle");
        tokens.env_change_database(database, "");
        tokens.env_change_packet_size(packet_size);
        tokens.env_change_collation(COLLATION_LATIN1_CI_AS);
        if feature_ext {
            tokens.feature_ext_ack();
        }
        tokens.done_result(DoneStatus::empty(), 0);
        self.messages
            .write_typed_message(PacketType::Reply, &tokens.into_inner())
            .await?;
        self.messages.set_packet_size(u32::from(packet_size));
        Ok(())
    }

    async fn execute_batch(&mut self, sql: &str) -> anyhow::Result<()> {
        self.execute_text(sql, false).await
    }

    async fn execute_rpc(&mut self, request: RpcRequest) -> anyhow::Result<()> {
        for (idx, parameter) in request.parameters.iter().enumerate() {
            if let Some(error) = validate_rpc_parameter(idx + 1, parameter) {
                return self.send_engine_error(&error).await;
            }
        }

        let is_executesql = match &request.target {
            RpcTarget::System(proc_id::SP_EXECUTESQL) => true,
            RpcTarget::Named(name) => name.eq_ignore_ascii_case("sp_executesql"),
            _ => false,
        };

        if is_executesql {
            // When SQL and declarations are positional, a following named
            // parameter such as @statement is user data.
            let positional = request
                .parameters
                .first()
                .is_some_and(|p| p.name.is_empty());
            let sql_name = if request.parameter("statement").is_some() {
                "statement"
            } else {
                "stmt"
            };
            let statement = if positional {
                request.parameters.first()
            } else {
                request.parameter(sql_name)
            }
            .map(|parameter| parameter.value.to_display_string());
            let Some(statement) = statement else {
                return self
                    .send_engine_error(&EngineError::new(
                        214,
                        16,
                        2,
                        "Procedure expects parameter '@statement' of type 'ntext/nchar/nvarchar'.",
                        1,
                    ))
                    .await;
            };

            // Bind once, replacing any previous value under the same name.
            let mut bound = String::new();
            let logging = tracing::enabled!(tracing::Level::DEBUG);
            for parameter in request.parameters {
                let name = parameter.name.trim_start_matches('@').to_lowercase();
                if name.is_empty() || (!positional && (name == sql_name || name == "params")) {
                    continue;
                }
                if logging && bound.len() <= 4000 {
                    if !bound.is_empty() {
                        bound.push_str(", ");
                    }
                    bound.push_str(&parameter.name);
                    bound.push('=');
                    bound.push_str(&parameter.value.to_display_string());
                }
                self.session.variables.insert(name, parameter.value);
            }

            debug!(
                sql = %truncate(&statement, 4000),
                params = %truncate(&bound, 1000),
                "sp_executesql"
            );
            return self.execute_text(&statement, true).await;
        }

        match request.target {
            RpcTarget::Named(name) => {
                let outcome = execute_named_rpc(
                    &self.shared.engine,
                    &mut self.session,
                    &name,
                    &request.parameters,
                );
                self.send_outcome(&outcome, true).await
            }
            RpcTarget::System(id) => {
                self.send_engine_error(&EngineError::unsupported(
                    format!("RPC procedure id {id}"),
                    1,
                ))
                .await
            }
        }
    }

    async fn send_outcome(&mut self, outcome: &BatchOutcome, is_rpc: bool) -> anyhow::Result<()> {
        if std::env::var_os("NOELLE_DUMP_RESULTS").is_some() {
            dump_results(outcome);
        }
        let payload = encode_reply(outcome, is_rpc);
        self.messages
            .write_typed_message(PacketType::Reply, &payload)
            .await?;
        Ok(())
    }

    async fn send_engine_error(&mut self, error: &EngineError) -> anyhow::Result<()> {
        let mut tokens = TokenWriter::with_capacity(256);
        tokens.error(&error_message(error));
        tokens.done_result(DoneStatus::ERROR, 0);
        self.messages
            .write_typed_message(PacketType::Reply, &tokens.into_inner())
            .await?;
        Ok(())
    }

    /// Applies a TDS transaction manager request. Clients that negotiate 7.2
    /// or later send `BEGIN`/`COMMIT`/`ROLLBACK` this way, and the engine's
    /// counter is the same one the SQL statements use.
    async fn execute_transaction(
        &mut self,
        operation: noelle_tds::transaction::Operation,
    ) -> anyhow::Result<()> {
        use noelle_tds::transaction::Operation;
        let result = match operation {
            Operation::Begin { .. } => {
                self.shared.engine.begin_transaction(&mut self.session);
                Ok(())
            }
            Operation::Commit { .. } => self.shared.engine.commit_transaction(&mut self.session),
            Operation::Rollback { name } if !name.is_empty() => self
                .shared
                .engine
                .rollback_to_savepoint(&mut self.session, &name),
            Operation::Rollback { .. } => {
                self.shared.engine.rollback_transaction(&mut self.session)
            }
            Operation::Save { name } => {
                self.shared
                    .engine
                    .save_transaction(&mut self.session, &name);
                Ok(())
            }
            Operation::Other(code) => Err(EngineError::unsupported(
                format!("transaction manager request 0x{code:02X}"),
                1,
            )),
        };
        match result {
            Ok(()) => {
                let mut tokens = TokenWriter::with_capacity(32);
                tokens.done_result(DoneStatus::empty(), 0);
                self.messages
                    .write_typed_message(PacketType::Reply, &tokens.into_inner())
                    .await?;
            }
            Err(error) => self.send_engine_error(&error).await?,
        }
        Ok(())
    }
}

/// Executes a named-procedure RPC. `sp_executesql` has its own path because it
/// binds a statement rather than calling a stored procedure.
#[must_use]
pub fn execute_named_rpc(
    engine: &Engine,
    session: &mut Session,
    name: &str,
    parameters: &[RpcParameter],
) -> BatchOutcome {
    let arguments = parameters
        .iter()
        .map(|parameter| ProcedureArgument {
            table: None,
            name: if parameter.name.is_empty() {
                None
            } else {
                Some(parameter.name.trim_start_matches('@').to_owned())
            },
            value: if parameter.is_default() {
                None
            } else {
                Some(parameter.value.clone())
            },
            output: parameter.is_output(),
        })
        .collect::<Vec<_>>();

    let called = engine.call_procedure(session, name, &arguments);
    let mut named = std::collections::HashMap::new();
    for parameter in called.parameters.iter().filter(|p| p.output) {
        named
            .entry(parameter.name.to_ascii_lowercase())
            .or_insert(parameter);
    }
    let mut outputs = Vec::new();
    for (index, parameter) in parameters.iter().enumerate() {
        if !parameter.is_output() {
            continue;
        }
        let wanted = parameter.name.trim_start_matches('@');
        let value = if wanted.is_empty() {
            called.parameters.get(index)
        } else {
            named.get(&wanted.to_ascii_lowercase()).copied()
        };
        let Some(value) = value else {
            continue;
        };
        outputs.push(OutputParameter {
            name: parameter.name.clone(),
            ordinal: u16::try_from(index + 1).unwrap_or(u16::MAX),
            data_type: value.data_type,
            value: value.value.clone(),
        });
    }
    let mut outcome = called.outcome;
    if outcome.error.is_none() {
        outcome.return_status = Some(called.return_status);
        outcome.output_parameters = outputs;
    }
    outcome
}

/// Encodes the reply token stream for one batch or RPC. Keeping this pure makes
/// the `RETURNVALUE`/`RETURNSTATUS` order testable without a socket.
#[must_use]
pub fn encode_reply(outcome: &BatchOutcome, is_rpc: bool) -> Vec<u8> {
    let mut tokens = TokenWriter::with_capacity(1024);
    for info in &outcome.infos {
        tokens.info(&info_message(info));
    }

    let result_count = outcome.result_sets.len();
    let error_follows = outcome.error.is_some();
    for (index, result) in outcome.result_sets.iter().enumerate() {
        tokens.colmetadata(&result.columns);
        for row in &result.rows {
            tokens.row(&result.columns, row);
        }
        let more = index + 1 < result_count || error_follows;
        let mut status = DoneStatus::COUNT;
        if more {
            status |= DoneStatus::MORE;
        }
        tokens.done(
            token_id::DONE,
            status,
            0,
            u64::try_from(result.rows.len()).unwrap_or(0),
        );
    }

    if let Some(error) = &outcome.error {
        for prior in &outcome.preceding_errors {
            tokens.error(&error_message(prior));
        }
        tokens.error(&error_message(error));
        for extra in &outcome.extra_errors {
            tokens.error(&error_message(extra));
        }
        tokens.done_result(DoneStatus::ERROR, 0);
    } else if result_count == 0 {
        tokens.done_result(DoneStatus::COUNT, outcome.rows_affected);
    }

    if is_rpc {
        for output in &outcome.output_parameters {
            tokens.return_value(
                output.ordinal,
                &output.name,
                true,
                output.data_type,
                true,
                &output.value,
            );
        }
        tokens.return_status(outcome.return_status.unwrap_or(0));
    }

    tokens.into_inner()
}

async fn refuse_login<S>(messages: &mut MessageStream<S>, reason: &str) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut tokens = TokenWriter::with_capacity(128);
    tokens.error(&ServerMessage {
        number: 18_456,
        class: 14,
        state: 1,
        message: format!("Login failed for user. {reason}"),
        server: "noelle".to_owned(),
        procedure: String::new(),
        line: 1,
    });
    tokens.done_result(DoneStatus::ERROR, 0);
    messages
        .write_typed_message(PacketType::Reply, &tokens.into_inner())
        .await?;
    Err(anyhow::anyhow!("login refused"))
}

fn error_message(error: &EngineError) -> ServerMessage {
    ServerMessage {
        number: error.number,
        class: error.class,
        state: error.state,
        message: error.message.clone(),
        server: "noelle".to_owned(),
        procedure: error.procedure.clone(),
        line: error.line,
    }
}

fn info_message(info: &InfoMessage) -> ServerMessage {
    ServerMessage {
        number: info.number,
        class: info.class,
        state: 1,
        message: info.message.clone(),
        server: "noelle".to_owned(),
        procedure: String::new(),
        line: 1,
    }
}

/// A TDS 7.2+ `SQLBatch` starts with an `AllHeaders` block, then UTF-16LE
/// text. The block's first `u32` is its own total length and the second is
/// that length minus eight, which is enough to detect it without guessing.
fn decode_sql_batch(payload: &[u8]) -> String {
    let mut body = payload;
    if payload.len() >= 8 {
        let total = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        let header_len =
            u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
        let looks_like_headers =
            total >= 8 && total <= payload.len() && header_len.checked_add(4) == Some(total);
        if looks_like_headers {
            body = &payload[total..];
        }
    }
    decode_utf16le(body)
}

/// SQL batch text and RPC string parameters are UTF-16LE on the wire.
fn decode_utf16le(bytes: &[u8]) -> String {
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    String::from_utf16_lossy(&units)
}

/// The delay of a batch that is exactly `WAITFOR DELAY '<time>'`, which the
/// session can wait on asynchronously.
fn waitfor_delay(sql: &str) -> Option<std::time::Duration> {
    if !sql.to_ascii_uppercase().contains("WAITFOR") {
        return None;
    }
    let statements = noelle_engine::frontend::parse_batch(sql).ok()?;
    match statements.as_slice() {
        [noelle_engine::ir::Statement::WaitFor { delay: Some(delay) }] => Some(*delay),
        _ => None,
    }
}

/// A statement that takes longer than this is worth a warning: a hung client
/// is otherwise invisible in the log.
const SLOW_STATEMENT: std::time::Duration = std::time::Duration::from_secs(1);

fn log_if_slow(started: std::time::Instant, sql: &str, error: Option<&EngineError>) {
    let elapsed = started.elapsed();
    if elapsed >= SLOW_STATEMENT {
        warn!(
            ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            error = error.map(|error| error.number),
            sql = %truncate(sql, 400),
            "slow statement"
        );
    }
}

/// Prints the shape of each result set and any value whose variant does not
/// fit its declared column. Only used while diagnosing a client decode error.
fn dump_results(outcome: &BatchOutcome) {
    for (index, set) in outcome.result_sets.iter().enumerate() {
        info!(
            set = index,
            rows = set.rows.len(),
            columns = ?set.columns.iter().map(|column| (&column.name, column.data_type)).collect::<Vec<_>>(),
            "result set"
        );
        if let Some(row) = set.rows.first() {
            info!(?row, "first row");
        }
        let mut reported = std::collections::BTreeSet::new();
        for row in &set.rows {
            for (column, value) in set.columns.iter().zip(row) {
                if !value.is_null()
                    && !fits_column(column.data_type, value)
                    && reported.insert(column.name.clone())
                {
                    warn!(
                        column = %column.name,
                        declared = ?column.data_type,
                        actual = ?value,
                        "result value does not fit its column"
                    );
                }
            }
        }
    }
}

fn fits_column(declared: noelle_types::SqlType, value: &noelle_types::SqlValue) -> bool {
    use noelle_types::{SqlType, SqlValue};
    match (declared, value) {
        (_, SqlValue::Null) => true,
        (
            SqlType::Decimal { .. },
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Decimal(_)
            | SqlValue::Money(_),
        ) => true,
        (SqlType::Money | SqlType::SmallMoney, SqlValue::Money(_)) => true,
        (SqlType::Date, SqlValue::Date(_) | SqlValue::DateTime(_)) => true,
        (SqlType::Time { .. }, SqlValue::Time(_) | SqlValue::DateTime(_)) => true,
        (SqlType::DateTime2 { .. }, SqlValue::DateTime(_) | SqlValue::Date(_)) => true,
        (SqlType::DateTime | SqlType::SmallDateTime, SqlValue::DateTime(_)) => true,
        (
            SqlType::Char { .. }
            | SqlType::VarChar { .. }
            | SqlType::NChar { .. }
            | SqlType::NVarChar { .. },
            SqlValue::String(_) | SqlValue::Xml(_),
        ) => true,
        (SqlType::Xml, SqlValue::Xml(_) | SqlValue::String(_)) => true,
        (SqlType::Geography, SqlValue::Geography { .. }) => true,
        (SqlType::Binary { .. } | SqlType::VarBinary { .. }, SqlValue::Binary(_)) => true,
        (declared, value) => value.data_type() == Some(declared),
    }
}

fn validate_rpc_parameter(position: usize, parameter: &RpcParameter) -> Option<EngineError> {
    use noelle_types::{MAX_LENGTH, SqlType, SqlValue};

    let exceeds = match (parameter.declared, &parameter.value) {
        (_, SqlValue::Null) => false,
        (SqlType::VarChar { length } | SqlType::Char { length }, SqlValue::String(s))
            if length != MAX_LENGTH =>
        {
            s.chars().count() > usize::from(length)
        }
        (SqlType::NVarChar { length } | SqlType::NChar { length }, SqlValue::String(s))
            if length != MAX_LENGTH =>
        {
            s.encode_utf16().count() > usize::from(length)
        }
        (SqlType::VarBinary { length } | SqlType::Binary { length }, SqlValue::Binary(b))
            if length != MAX_LENGTH =>
        {
            b.len() > usize::from(length)
        }
        _ => false,
    };
    if !exceeds {
        return None;
    }
    Some(EngineError::new(
        8016,
        16,
        1,
        format!(
            "The incoming tabular data stream (TDS) remote procedure call (RPC) protocol stream \
             is incorrect. Parameter {} (\"{}\"): The supplied value is not a valid instance of \
             data type {}. Check the source data for invalid values.",
            position,
            parameter.name,
            parameter.declared.base_name()
        ),
        1,
    ))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}…")
}
