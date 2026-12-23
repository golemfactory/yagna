use std::time::Duration;

use actix::prelude::*;
use chrono::Utc;
use futures::channel::oneshot;
use futures::{SinkExt, StreamExt};
use tokio::time::timeout;

#[cfg(feature = "sgx")]
use ya_client_model::activity::encrypted::RpcMessageError as SgxMessageError;
use ya_client_model::activity::{ActivityState, ActivityUsage, ExeScriptCommandResult};
use ya_core_model::activity::*;
use ya_counters::message::GetCounters;
use ya_service_bus::{Error as RpcError, RpcEnvelope, RpcStreamCall};

use crate::error::Error;
use crate::manifest::{ManifestValidatorExt, ScriptValidator};
use crate::message::GetBatchResults;
use crate::runtime::Runtime;
use crate::{ExeUnit, RuntimeRef};

const MAX_REQUEST_TIMEOUT: f32 = 24.0 * 60.0 * 60.0;

fn timeout_duration(timeout: Option<f32>) -> Result<Duration, RpcMessageError> {
    let Some(timeout) = timeout else {
        return Ok(Duration::default());
    };

    if !timeout.is_finite() {
        return Err(RpcMessageError::BadRequest(
            "Timeout must be finite".to_string(),
        ));
    }
    if timeout < 0.0 {
        return Err(RpcMessageError::BadRequest(
            "Timeout must not be negative".to_string(),
        ));
    }
    if timeout > MAX_REQUEST_TIMEOUT {
        return Err(RpcMessageError::BadRequest(format!(
            "Timeout {} exceeds maximum {}",
            timeout, MAX_REQUEST_TIMEOUT
        )));
    }

    Ok(Duration::from_secs_f32(timeout))
}

impl<R: Runtime> Handler<RpcEnvelope<Exec>> for ExeUnit<R> {
    type Result = <RpcEnvelope<Exec> as Message>::Result;

    fn handle(&mut self, msg: RpcEnvelope<Exec>, ctx: &mut Self::Context) -> Self::Result {
        log::debug!("Received Exec message: {:?}", msg.as_ref());
        self.ctx.verify_request(msg.caller(), &msg.activity_id)?;

        let batch_id = msg.batch_id.clone();
        let msg = msg.into_inner();

        if self.state.batches.contains_key(&batch_id) {
            let m = format!("Batch {} already exists", batch_id);
            return Err(RpcMessageError::BadRequest(m));
        }

        let validator = self.ctx.supervise.manifest.validator::<ScriptValidator>();
        if let Err(e) = validator.with(|c| c.validate(msg.exe_script.iter())) {
            let m = format!("Manifest violation in ExeScript: {}", e);
            return Err(RpcMessageError::BadRequest(m));
        }

        let (tx, rx) = oneshot::channel();
        self.state.start_batch(msg.clone(), tx);

        RuntimeRef::from_ctx(ctx)
            .exec(
                msg,
                self.runtime.clone(),
                self.transfers.clone(),
                self.events.tx.clone(),
                rx,
            )
            .into_actor(self)
            .spawn(ctx);

        Ok(batch_id)
    }
}

impl<R: Runtime> Handler<RpcEnvelope<GetState>> for ExeUnit<R> {
    type Result = <RpcEnvelope<GetState> as Message>::Result;

    fn handle(&mut self, msg: RpcEnvelope<GetState>, _: &mut Self::Context) -> Self::Result {
        self.ctx.verify_request(msg.caller(), &msg.activity_id)?;

        Ok(ActivityState {
            state: self.state.inner,
            reason: None,
            error_message: None,
        })
    }
}

impl<R: Runtime> Handler<RpcEnvelope<GetUsage>> for ExeUnit<R> {
    type Result = ActorResponse<Self, Result<ActivityUsage, RpcMessageError>>;

    fn handle(&mut self, msg: RpcEnvelope<GetUsage>, _: &mut Self::Context) -> Self::Result {
        if let Err(e) = self.ctx.verify_request(msg.caller(), &msg.activity_id) {
            return ActorResponse::reply(Err(e.into()));
        }

        let counters = self.counters.clone();
        let fut = async move {
            let resp = match counters.send(GetCounters).await {
                Ok(r) => r,
                Err(e) => {
                    log::warn!("Unable to report activity usage: {:?}", e);
                    return Err(Error::from(e).into());
                }
            };

            match resp {
                Ok(data) => Ok(ActivityUsage {
                    current_usage: Some(data),
                    timestamp: Utc::now().timestamp(),
                }),
                Err(e) => Err(Error::from(e).into()),
            }
        };

        ActorResponse::r#async(fut.into_actor(self))
    }
}

impl<R: Runtime> Handler<RpcEnvelope<GetRunningCommand>> for ExeUnit<R> {
    type Result = <RpcEnvelope<GetRunningCommand> as Message>::Result;

    fn handle(
        &mut self,
        msg: RpcEnvelope<GetRunningCommand>,
        _: &mut Self::Context,
    ) -> Self::Result {
        self.ctx.verify_request(msg.caller(), &msg.activity_id)?;
        let commands = self
            .state
            .batches
            .values()
            .filter_map(|b| b.running_command())
            .collect::<Vec<_>>();

        if !commands.is_empty() {
            return Ok(commands);
        }

        Err(RpcMessageError::NotFound(format!(
            "No running command within activity: {}",
            msg.activity_id
        )))
    }
}

impl<R: Runtime> Handler<RpcEnvelope<GetExecBatchResults>> for ExeUnit<R> {
    type Result = ActorResponse<Self, Result<Vec<ExeScriptCommandResult>, RpcMessageError>>;

    fn handle(
        &mut self,
        msg: RpcEnvelope<GetExecBatchResults>,
        ctx: &mut Self::Context,
    ) -> Self::Result {
        if let Err(err) = self.ctx.verify_request(msg.caller(), &msg.activity_id) {
            return ActorResponse::reply(Err(err.into()));
        }

        let batch = match self.state.batches.get(&msg.batch_id) {
            Some(batch) => batch,
            None => {
                let err = RpcMessageError::NotFound(format!("batch_id = {}", msg.batch_id));
                return ActorResponse::reply(Err(err));
            }
        };
        let await_idx = match batch.exec.exe_script.len() {
            0 => return ActorResponse::reply(Ok(Vec::new())),
            len => msg.command_index.unwrap_or(len - 1),
        };

        let address = ctx.address();
        let duration = match timeout_duration(msg.timeout) {
            Ok(duration) => duration,
            Err(err) => return ActorResponse::reply(Err(err)),
        };
        let notifier = batch.notifier.clone();

        let idx = msg.command_index;
        let batch_id = msg.batch_id.clone();

        let fut = async move {
            if timeout(duration, notifier.when(move |i| i >= await_idx))
                .await
                .is_err()
                && msg.command_index.is_some()
            {
                return Err(RpcMessageError::Timeout);
            }
            match address.send(GetBatchResults { batch_id, idx }).await {
                Ok(results) => Ok(results.0),
                _ => Ok(Vec::new()),
            }
        };

        ActorResponse::r#async(fut.into_actor(self))
    }
}

impl<R: Runtime> Handler<RpcStreamCall<StreamExecBatchResults>> for ExeUnit<R> {
    type Result = ActorResponse<Self, Result<(), RpcError>>;

    fn handle(
        &mut self,
        msg: RpcStreamCall<StreamExecBatchResults>,
        _: &mut Self::Context,
    ) -> Self::Result {
        if let Err(e) = self.ctx.verify_request(&msg.caller, &msg.body.activity_id) {
            return ActorResponse::reply(Err(RpcError::GsbBadRequest(e.to_string())));
        }
        let batch = match self.state.batches.get_mut(&msg.body.batch_id) {
            Some(batch) => batch,
            _ => {
                let msg = format!("Unknown batch: {}", msg.body.batch_id);
                return ActorResponse::reply(Err(RpcError::GsbBadRequest(msg)));
            }
        };

        let rx = batch.stream.receiver().map(|r| match r {
            Ok(v) => Ok::<_, RpcError>(Ok(v)),
            Err(e) => Ok::<_, RpcError>(Err(RpcMessageError::Service(e.to_string()))),
        });
        let reply = msg
            .reply
            .sink_map_err(|e| RpcError::GsbFailure(e.to_string()));

        ActorResponse::r#async(async move { rx.forward(reply).await }.into_actor(self))
    }
}

#[cfg(feature = "iroh")]
impl<R: Runtime> Handler<RpcEnvelope<GetExeUnitAddress>> for ExeUnit<R> {
    type Result = <RpcEnvelope<GetExeUnitAddress> as Message>::Result;

    fn handle(
        &mut self,
        msg: RpcEnvelope<GetExeUnitAddress>,
        _: &mut Self::Context,
    ) -> Self::Result {
        self.ctx.verify_request(msg.caller(), &msg.activity_id)?;

        match &self.link {
            Some(link) => Ok(link.ticket()),
            None => Err(RpcMessageError::Service("No link endpoint".to_string())),
        }
    }
}

#[cfg(feature = "iroh")]
impl<R: Runtime> Handler<RpcEnvelope<AddControlMachine>> for ExeUnit<R> {
    type Result = <RpcEnvelope<AddControlMachine> as Message>::Result;

    fn handle(
        &mut self,
        msg: RpcEnvelope<AddControlMachine>,
        _: &mut Self::Context,
    ) -> Self::Result {
        self.ctx.verify_request(msg.caller(), &msg.activity_id)?;

        let caller = msg.caller().to_string();
        match &self.link {
            Some(link) => link
                .admit(caller, msg.into_inner())
                .map_err(RpcMessageError::BadRequest),
            None => Err(RpcMessageError::Service("No link endpoint".to_string())),
        }
    }
}

#[cfg(feature = "sgx")]
impl<R: Runtime> Handler<RpcEnvelope<sgx::CallEncryptedService>> for ExeUnit<R> {
    type Result = ResponseFuture<Result<Vec<u8>, RpcMessageError>>;

    fn handle(
        &mut self,
        msg: RpcEnvelope<sgx::CallEncryptedService>,
        ctx: &mut Context<Self>,
    ) -> Self::Result {
        use futures::prelude::*;
        use ya_client_model::activity::encrypted::{Request, RequestCommand, Response};

        let caller = msg.caller().to_string();
        if let Err(err) = self.ctx.verify_request(&caller, &msg.activity_id) {
            return Box::pin(async move { Err(err.into()) });
        }

        let me = ctx.address();
        let dec = self.ctx.crypto.ctx();
        let enc = self.ctx.crypto.ctx();

        async move {
            let request: Request = dec
                .decrypt(msg.bytes.as_slice())
                .map_err(|e| SgxMessageError::BadRequest(format!("Decryption error: {:?}", e)))?;
            let activity_id = request.activity_id;
            let batch_id = request.batch_id;
            let timeout = request.timeout;

            Ok(match request.command {
                RequestCommand::Exec { exe_script } => {
                    let msg = Exec {
                        activity_id,
                        batch_id,
                        timeout,
                        exe_script,
                    };
                    Response::Exec(
                        me.send(RpcEnvelope::with_caller(caller.clone(), msg))
                            .await
                            .map_err(|_| {
                                SgxMessageError::Service("fatal: exe-unit disconnected".to_string())
                            })?
                            .map_err(rpc_to_sgx_error),
                    )
                }
                RequestCommand::GetExecBatchResults { command_index } => {
                    let msg = GetExecBatchResults {
                        activity_id,
                        batch_id,
                        timeout,
                        command_index,
                    };
                    Response::GetExecBatchResults(
                        me.send(RpcEnvelope::with_caller(caller.clone(), msg))
                            .await
                            .map_err(|_e| {
                                SgxMessageError::Service("fatal: exe-unit disconnected".to_string())
                            })?
                            .map_err(rpc_to_sgx_error),
                    )
                }
                RequestCommand::GetRunningCommand => {
                    let msg = GetRunningCommand {
                        activity_id,
                        timeout,
                    };
                    Response::GetRunningCommand(
                        me.send(RpcEnvelope::with_caller(caller, msg))
                            .await
                            .map_err(|_e| {
                                SgxMessageError::Service("fatal: exe-unit disconnected".to_string())
                            })?
                            .map_err(rpc_to_sgx_error),
                    )
                }
            })
        }
        .then(move |v| {
            let response = match v {
                Err(e) => Response::Error(e),
                Ok(v) => v,
            };
            match enc.encrypt(&response) {
                Ok(bytes) => future::ok(bytes),
                Err(err) => future::err(RpcMessageError::BadRequest(format!(
                    "Encryption error: {:?}",
                    err
                ))),
            }
        })
        .boxed_local()
    }
}

#[cfg(feature = "sgx")]
fn rpc_to_sgx_error(error: RpcMessageError) -> SgxMessageError {
    match error {
        RpcMessageError::Service(m) => SgxMessageError::Service(m),
        RpcMessageError::Activity(m) => SgxMessageError::Activity(m),
        RpcMessageError::BadRequest(m) => SgxMessageError::BadRequest(m),
        RpcMessageError::UsageLimitExceeded(m) => SgxMessageError::UsageLimitExceeded(m),
        RpcMessageError::NotFound(m) => SgxMessageError::NotFound(m),
        RpcMessageError::Forbidden(m) => SgxMessageError::Forbidden(m),
        RpcMessageError::Timeout => SgxMessageError::Timeout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_duration_rejects_values_that_would_panic() {
        assert!(timeout_duration(Some(-1.0)).is_err());
        assert!(timeout_duration(Some(f32::NAN)).is_err());
        assert!(timeout_duration(Some(f32::INFINITY)).is_err());
        assert!(timeout_duration(Some(MAX_REQUEST_TIMEOUT + 1.0)).is_err());
    }

    #[test]
    fn timeout_duration_accepts_valid_values() {
        assert_eq!(timeout_duration(None).unwrap(), Duration::default());
        assert_eq!(
            timeout_duration(Some(2.5)).unwrap(),
            Duration::from_millis(2500)
        );
    }
}
