//! Retained blocking preparation under the installed STANDARD/JSONPath profile.

use std::{collections::BTreeSet, sync::Arc, time::Instant as StdInstant};

use rustack_stepfunctions_core::{
    AslCompiler, AslError, CallbackCommand, CallbackToken, ClockSample, DiagnosticSeverity,
    EvaluationContext, ExecutionArn, ExecutionDriver, ExecutionLimits, ExecutionOutcome,
    ExecutionSource, Payload, PreparedDefinition, RegistryCommand, RoleArn, StateMachineArn,
    StopReason, Tags, TenantScope, UuidSource,
};
use rustack_stepfunctions_http::{HttpError, Request, Response};
use rustack_stepfunctions_model::{
    StepFunctionsError, StepFunctionsErrorCode as Code, StepFunctionsOperation as Op, input,
    output,
    types::{
        EncryptionConfiguration, EncryptionType, ExecutionStatus, IncludedData, InspectionData,
        InspectionLevel, LogLevel, LoggingConfiguration, StateMachineType, Tag,
        TestExecutionStatus, TracingConfiguration, ValidateStateMachineDefinitionDiagnostic,
        ValidateStateMachineDefinitionResultCode, ValidateStateMachineDefinitionSeverity,
    },
};

use super::{
    error::{callback, error, source},
    pages::{Binding, Flags},
};

pub(super) enum Prepared {
    Command(RegistryCommand, Op),
    Page(Binding, Option<String>, RegistryCommand),
    Callback(CallbackCommand, Op),
    Ready(Response),
}
#[allow(clippy::too_many_lines)]
pub(super) fn prepare(
    request: Request,
    compiler: &AslCompiler,
    scope: &TenantScope,
    callbacks: bool,
) -> Result<Prepared, StepFunctionsError> {
    request.validate().map_err(|e| {
        let code = match &e {
            HttpError::Field(code) => *code,
            _ => Code::ValidationException,
        };
        source(code, e)
    })?;
    let op = request.operation();
    let command = match request {
        Request::CreateStateMachine(v) => create(*v, compiler, scope)?,
        Request::UpdateStateMachine(v) => update(&v, compiler, scope)?,
        Request::DeleteStateMachine(v) => {
            RegistryCommand::Delete(machine(&v.state_machine_arn, scope)?)
        }
        Request::DescribeStateMachine(v) => {
            included(v.included_data.as_ref())?;
            RegistryCommand::Machine(machine(&v.state_machine_arn, scope)?)
        }
        Request::ListStateMachineVersions(v) => {
            let arn = machine(&v.state_machine_arn, scope)?;
            if v.next_token.is_some() {
                return Err(error(Code::InvalidToken));
            }
            RegistryCommand::Machine(arn)
        }
        Request::StartExecution(v) => RegistryCommand::Start(
            machine(&v.state_machine_arn, scope)?,
            v.name
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|e| source(Code::InvalidName, e))?,
            Payload::parse(v.input.as_deref().unwrap_or("{}").as_bytes())
                .map_err(|e| source(Code::InvalidExecutionInput, e))?,
            v.trace_header,
        ),
        Request::DescribeExecution(v) => {
            included(v.included_data.as_ref())?;
            RegistryCommand::Execution(execution(&v.execution_arn, scope)?)
        }
        Request::StopExecution(v) => RegistryCommand::Stop(
            execution(&v.execution_arn, scope)?,
            StopReason::new(v.error, v.cause).map_err(|e| source(Code::ValidationException, e))?,
        ),
        Request::RedriveExecution(v) => {
            RegistryCommand::Redrive(execution(&v.execution_arn, scope)?)
        }
        Request::TestState(v) => {
            return Ok(Prepared::Ready(test_state(&v, compiler)?.into()));
        }
        Request::DescribeStateMachineForExecution(v) => {
            included(v.included_data.as_ref())?;
            RegistryCommand::Execution(execution(&v.execution_arn, scope)?)
        }
        Request::TagResource(v) => {
            RegistryCommand::Tag(machine(&v.resource_arn, scope)?, tags(v.tags)?)
        }
        Request::UntagResource(v) => RegistryCommand::Untag(
            machine(&v.resource_arn, scope)?,
            Tags::new(v.tag_keys.into_iter().map(|k| (k, String::new())).collect())
                .map_err(|e| source(Code::ValidationException, e))?,
        ),
        Request::ListTagsForResource(v) => {
            RegistryCommand::Machine(machine(&v.resource_arn, scope)?)
        }
        Request::ValidateStateMachineDefinition(v) => {
            return Ok(Prepared::Ready(validate(&v, compiler)?.into()));
        }
        Request::ListStateMachines(v) => {
            return Ok(Prepared::Page(
                Binding {
                    op,
                    resource: String::new(),
                    flags: Flags::new(v.max_results, None, false, true)?,
                },
                token(v.next_token)?,
                RegistryCommand::Machines,
            ));
        }
        Request::ListExecutions(v) => {
            if v.map_run_arn.is_some()
                || v.redrive_filter.is_some()
                || matches!(v.status_filter, Some(ExecutionStatus::PendingRedrive))
            {
                return Err(error(Code::UnsupportedOperation));
            }
            let arn = machine(
                v.state_machine_arn
                    .as_deref()
                    .ok_or_else(|| error(Code::ValidationException))?,
                scope,
            )?;
            return Ok(Prepared::Page(
                Binding {
                    op,
                    resource: arn.as_str().into(),
                    flags: Flags::new(v.max_results, v.status_filter, false, true)?,
                },
                token(v.next_token)?,
                RegistryCommand::Executions(arn),
            ));
        }
        Request::GetExecutionHistory(v) => return history(*v, scope),
        request => return callback_request(request, callbacks),
    };
    Ok(Prepared::Command(command, op))
}
fn callback_request(request: Request, enabled: bool) -> Result<Prepared, StepFunctionsError> {
    if !enabled {
        return Err(error(Code::UnsupportedOperation));
    }
    let op = request.operation();
    let command = match request {
        Request::SendTaskSuccess(v) => CallbackCommand::success(
            CallbackToken::try_from(v.task_token).map_err(callback)?,
            v.output.as_bytes(),
        )
        .map_err(callback)?,
        Request::SendTaskFailure(v) => CallbackCommand::failure(
            CallbackToken::try_from(v.task_token).map_err(callback)?,
            v.error,
            v.cause,
        )
        .map_err(callback)?,
        Request::SendTaskHeartbeat(v) => {
            CallbackCommand::heartbeat(CallbackToken::try_from(v.task_token).map_err(callback)?)
        }
        _ => return Err(error(Code::UnsupportedOperation)),
    };
    Ok(Prepared::Callback(command, op))
}

fn history(
    v: input::GetExecutionHistoryInput,
    scope: &TenantScope,
) -> Result<Prepared, StepFunctionsError> {
    let arn = execution(&v.execution_arn, scope)?;
    Ok(Prepared::Page(
        Binding {
            op: Op::GetExecutionHistory,
            resource: arn.as_str().into(),
            flags: Flags::new(
                v.max_results,
                None,
                v.reverse_order.unwrap_or(false),
                v.include_execution_data.unwrap_or(true),
            )?,
        },
        token(v.next_token)?,
        RegistryCommand::Execution(arn),
    ))
}
fn create(
    v: input::CreateStateMachineInput,
    compiler: &AslCompiler,
    scope: &TenantScope,
) -> Result<RegistryCommand, StepFunctionsError> {
    profile(
        v.r#type.as_ref(),
        v.logging_configuration.as_ref(),
        v.tracing_configuration.as_ref(),
        v.encryption_configuration.as_ref(),
        v.publish,
        v.version_description.as_deref(),
    )?;
    Ok(RegistryCommand::Create(
        v.name.parse().map_err(|e| source(Code::InvalidName, e))?,
        definition(compiler, &v.definition)?,
        role(&v.role_arn, scope)?,
        tags(v.tags)?,
    ))
}
fn update(
    v: &input::UpdateStateMachineInput,
    compiler: &AslCompiler,
    scope: &TenantScope,
) -> Result<RegistryCommand, StepFunctionsError> {
    profile(
        None,
        v.logging_configuration.as_ref(),
        v.tracing_configuration.as_ref(),
        v.encryption_configuration.as_ref(),
        v.publish,
        v.version_description.as_deref(),
    )?;
    if v.definition.is_none() && v.role_arn.is_none() {
        return Err(error(Code::MissingRequiredParameter));
    }
    Ok(RegistryCommand::Update(
        machine(&v.state_machine_arn, scope)?,
        v.definition
            .as_deref()
            .map(|v| definition(compiler, v))
            .transpose()?,
        v.role_arn.as_deref().map(|v| role(v, scope)).transpose()?,
    ))
}
fn definition(
    compiler: &AslCompiler,
    text: &str,
) -> Result<PreparedDefinition, StepFunctionsError> {
    Ok(PreparedDefinition::new(
        compiler
            .compile(text.as_bytes())
            .map_err(|e| source(Code::InvalidDefinition, e))?
            .machine()
            .clone(),
    ))
}
fn role(text: &str, scope: &TenantScope) -> Result<RoleArn, StepFunctionsError> {
    let role: RoleArn = text.parse().map_err(|e| source(Code::InvalidArn, e))?;
    if !role.as_str().starts_with(&format!(
        "arn:{}:iam::{}:role/",
        scope.partition(),
        scope.account()
    )) {
        return Err(error(Code::InvalidArn));
    }
    Ok(role)
}
fn tags(values: Vec<Tag>) -> Result<Tags, StepFunctionsError> {
    Tags::new(
        values
            .into_iter()
            .map(|t| {
                Ok((
                    t.key.ok_or_else(|| error(Code::ValidationException))?,
                    t.value.unwrap_or_default(),
                ))
            })
            .collect::<Result<Vec<_>, StepFunctionsError>>()?,
    )
    .map_err(|e| source(Code::ValidationException, e))
}
fn scoped(text: &str, scope: &TenantScope) -> Result<(), StepFunctionsError> {
    if text.starts_with(&format!(
        "arn:{}:states:{}:{}:",
        scope.partition(),
        scope.region(),
        scope.account()
    )) {
        Ok(())
    } else {
        Err(error(Code::InvalidArn))
    }
}
fn machine(text: &str, scope: &TenantScope) -> Result<StateMachineArn, StepFunctionsError> {
    let value: StateMachineArn = text.parse().map_err(|e| source(Code::InvalidArn, e))?;
    scoped(value.as_str(), scope)?;
    Ok(value)
}
fn execution(text: &str, scope: &TenantScope) -> Result<ExecutionArn, StepFunctionsError> {
    let value: ExecutionArn = text.parse().map_err(|e| source(Code::InvalidArn, e))?;
    scoped(value.as_str(), scope)?;
    Ok(value)
}
fn token(value: Option<String>) -> Result<Option<String>, StepFunctionsError> {
    if value.as_ref().is_some_and(|t| {
        t.len() != 64
            || !t
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    }) {
        return Err(error(Code::InvalidToken));
    }
    Ok(value)
}
fn included(value: Option<&IncludedData>) -> Result<(), StepFunctionsError> {
    if value.is_some_and(|v| v != &IncludedData::AllData) {
        Err(error(Code::UnsupportedOperation))
    } else {
        Ok(())
    }
}
fn profile(
    kind: Option<&StateMachineType>,
    logging: Option<&LoggingConfiguration>,
    tracing: Option<&TracingConfiguration>,
    encryption: Option<&EncryptionConfiguration>,
    publish: Option<bool>,
    version: Option<&str>,
) -> Result<(), StepFunctionsError> {
    if kind.is_some_and(|v| v != &StateMachineType::Standard) {
        return Err(error(Code::StateMachineTypeNotSupported));
    }
    if publish == Some(true)
        || version.is_some()
        || logging.is_some_and(|v| {
            v.level.as_ref().is_some_and(|l| l != &LogLevel::Off) || !v.destinations.is_empty()
        })
        || tracing.is_some_and(|v| v.enabled == Some(true))
        || encryption.is_some_and(|v| {
            v.r#type != EncryptionType::AwsOwnedKey
                || v.kms_key_id.is_some()
                || v.kms_data_key_reuse_period_seconds.is_some()
        })
    {
        return Err(error(Code::ValidationException));
    }
    Ok(())
}
fn validate(
    v: &input::ValidateStateMachineDefinitionInput,
    compiler: &AslCompiler,
) -> Result<output::ValidateStateMachineDefinitionOutput, StepFunctionsError> {
    profile(v.r#type.as_ref(), None, None, None, None, None)?;
    let limit = match v.max_results {
        None | Some(0) => 100,
        Some(n) => usize::try_from(n)
            .ok()
            .filter(|n| *n <= 100)
            .ok_or_else(|| error(Code::ValidationException))?,
    };
    let mut response = output::ValidateStateMachineDefinitionOutput::default();
    let diagnostics = match compiler.compile(v.definition.as_bytes()) {
        Ok(artifact) => {
            response.result = ValidateStateMachineDefinitionResultCode::Ok;
            artifact.warnings().to_vec()
        }
        Err(error) => {
            response.result = ValidateStateMachineDefinitionResultCode::Fail;
            vec![error.diagnostic().clone()]
        }
    };
    let warnings = v.severity == Some(ValidateStateMachineDefinitionSeverity::Warning);
    let mut diagnostics: Vec<_> = diagnostics
        .iter()
        .filter(|d| warnings || d.severity() == DiagnosticSeverity::Error)
        .map(|d| {
            let mut out = ValidateStateMachineDefinitionDiagnostic::default();
            out.code = d.code().into();
            out.message = d.message().into();
            out.location = Some(d.location().into());
            out.severity = if d.severity() == DiagnosticSeverity::Error {
                ValidateStateMachineDefinitionSeverity::Error
            } else {
                ValidateStateMachineDefinitionSeverity::Warning
            };
            out
        })
        .collect();
    response.truncated = Some(diagnostics.len() > limit);
    diagnostics.truncate(limit);
    response.diagnostics = diagnostics;
    Ok(response)
}

#[derive(Default)]
struct TestStateSource;

impl UuidSource for TestStateSource {
    fn next_uuid(&mut self) -> Result<uuid::Uuid, AslError> {
        Ok(uuid::Uuid::new_v4())
    }
}

impl ExecutionSource for TestStateSource {
    fn random_u64(&mut self) -> Result<u64, AslError> {
        Ok(rustack_core::rng::global().next_u64())
    }
}

#[allow(clippy::too_many_lines)]
fn test_state(
    v: &input::TestStateInput,
    compiler: &AslCompiler,
) -> Result<output::TestStateOutput, StepFunctionsError> {
    let mut state_val: serde_json::Value =
        serde_json::from_str(&v.definition).map_err(|_| error(Code::InvalidDefinition))?;
    let Some(state_obj) = state_val.as_object_mut() else {
        return Err(error(Code::InvalidDefinition));
    };
    let state_type = state_obj
        .get("Type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| error(Code::InvalidDefinition))?
        .to_owned();
    let input_raw = v.input.as_deref().unwrap_or("{}");
    let input_val: serde_json::Value =
        serde_json::from_str(input_raw).map_err(|_| error(Code::InvalidExecutionInput))?;

    let wants_inspection = matches!(
        v.inspection_level,
        Some(InspectionLevel::Info | InspectionLevel::Debug | InspectionLevel::Trace)
    );

    // Handle Task mock error output (including ASL Catch matching).
    if state_type == "Task"
        && let Some(ref mock) = v.mock
        && let Some(ref err_out) = mock.error_output
    {
        let err_code = err_out
            .error
            .clone()
            .unwrap_or_else(|| "States.TaskFailed".to_owned());
        let err_cause = err_out
            .cause
            .clone()
            .unwrap_or_else(|| "Mocked task failure".to_owned());
        if let Some(catches) = state_obj.get("Catch").and_then(serde_json::Value::as_array) {
            for clause in catches {
                let matches_err = clause
                    .get("ErrorEquals")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|e| {
                            e.as_str().is_some_and(|s| {
                                s == err_code || s == "States.ALL" || s == "States.TaskFailed"
                            })
                        })
                    });
                if matches_err
                    && let Some(next) = clause.get("Next").and_then(serde_json::Value::as_str)
                {
                    let err_payload = serde_json::json!({
                        "Error": err_code,
                        "Cause": err_cause,
                    });
                    let out_val = apply_simple_result_path(
                        &input_val,
                        clause.get("ResultPath").and_then(serde_json::Value::as_str),
                        err_payload,
                    );
                    let mut out = output::TestStateOutput::default();
                    out.status = Some(TestExecutionStatus::CaughtError);
                    out.next_state = Some(next.to_owned());
                    out.output = Some(out_val.to_string());
                    out.error = Some(err_code);
                    out.cause = Some(err_cause);
                    if wants_inspection {
                        let mut data = InspectionData::default();
                        data.input = Some(input_raw.to_owned());
                        out.inspection_data = Some(data);
                    }
                    return Ok(out);
                }
            }
        }
        let mut out = output::TestStateOutput::default();
        out.status = Some(TestExecutionStatus::Failed);
        out.error = Some(err_code);
        out.cause = Some(err_cause);
        if wants_inspection {
            let mut data = InspectionData::default();
            data.input = Some(input_raw.to_owned());
            out.inspection_data = Some(data);
        }
        return Ok(out);
    }

    // Rewrite mocked Task state into a Pass state so the real ASL engine applies
    // InputPath / Parameters / ResultPath / OutputPath / Next / End faithfully.
    let mock_result_raw = if state_type == "Task" {
        if let Some(ref mock) = v.mock {
            let res_str = mock.result.as_deref().unwrap_or("{}");
            let parsed_res: serde_json::Value =
                serde_json::from_str(res_str).map_err(|_| error(Code::InvalidOutput))?;
            state_obj.insert("Type".to_owned(), serde_json::json!("Pass"));
            state_obj.insert("Result".to_owned(), parsed_res);
            for key in [
                "Resource",
                "Retry",
                "Catch",
                "TimeoutSeconds",
                "HeartbeatSeconds",
                "TimeoutSecondsPath",
                "HeartbeatSecondsPath",
                "Credentials",
            ] {
                state_obj.remove(key);
            }
            if !state_obj.contains_key("Next") && !state_obj.contains_key("End") {
                state_obj.insert("End".to_owned(), serde_json::json!(true));
            }
            Some(res_str.to_owned())
        } else {
            return Err(error(Code::ValidationException));
        }
    } else {
        None
    };

    if state_type == "Wait" {
        for key in ["Seconds", "Timestamp", "SecondsPath", "TimestampPath"] {
            state_obj.remove(key);
        }
        state_obj.insert("Seconds".to_owned(), serde_json::json!(0));
        if !state_obj.contains_key("Next") && !state_obj.contains_key("End") {
            state_obj.insert("End".to_owned(), serde_json::json!(true));
        }
    } else if state_type == "Pass"
        && !state_obj.contains_key("Next")
        && !state_obj.contains_key("End")
    {
        state_obj.insert("End".to_owned(), serde_json::json!(true));
    }

    let mut targets = BTreeSet::new();
    if let Some(next) = state_obj.get("Next").and_then(serde_json::Value::as_str) {
        targets.insert(next.to_owned());
    }
    if let Some(def) = state_obj.get("Default").and_then(serde_json::Value::as_str) {
        targets.insert(def.to_owned());
    }
    if let Some(choices) = state_obj
        .get("Choices")
        .and_then(serde_json::Value::as_array)
    {
        for c in choices {
            if let Some(next) = c.get("Next").and_then(serde_json::Value::as_str) {
                targets.insert(next.to_owned());
            }
        }
    }
    targets.remove("__TestState__");

    let mut states_map = serde_json::Map::new();
    states_map.insert("__TestState__".to_owned(), state_val);
    for t in &targets {
        states_map.insert(t.clone(), serde_json::json!({ "Type": "Succeed" }));
    }
    let synthetic = serde_json::json!({
        "StartAt": "__TestState__",
        "States": states_map,
    });
    let machine_ir = compiler
        .compile(synthetic.to_string().as_bytes())
        .map_err(|e| source(Code::InvalidDefinition, e))?
        .machine()
        .clone();
    let payload =
        Payload::parse(input_raw.as_bytes()).map_err(|e| source(Code::InvalidExecutionInput, e))?;
    let now_utc = rustack_core::clock::global().now_utc();
    let context = EvaluationContext::from_value(&serde_json::json!({
        "Execution": {
            "Id": "arn:aws:states:us-east-1:000000000000:execution:test-state:test",
            "Name": "test",
            "Input": input_val,
            "StartTime": now_utc.to_rfc3339(),
        },
        "StateMachine": {
            "Id": "arn:aws:states:us-east-1:000000000000:stateMachine:test-state",
            "Name": "test-state",
        }
    }))
    .map_err(|_| error(Code::InternalFailure))?;
    let mut driver = ExecutionDriver::new(
        machine_ir.clone(),
        payload,
        context,
        ClockSample::new(StdInstant::now(), now_utc),
        ExecutionLimits::default(),
    )
    .map_err(|_| error(Code::InternalFailure))?;

    let mut src = TestStateSource;
    let mut next_state: Option<String> = None;
    for _ in 0..16 {
        let _ = driver.advance(ClockSample::new(StdInstant::now(), now_utc), &mut src);
        if let Ok(name) = machine_ir.state_name(driver.state())
            && name != "__TestState__"
            && next_state.is_none()
        {
            next_state = Some(name.to_owned());
        }
        if driver.outcome().is_some() {
            break;
        }
    }

    let mut out = output::TestStateOutput::default();
    out.next_state = next_state;
    if wants_inspection {
        let mut data = InspectionData::default();
        data.input = Some(input_raw.to_owned());
        data.result = mock_result_raw;
        out.inspection_data = Some(data);
    }
    match driver.outcome().map(Arc::as_ref) {
        Some(ExecutionOutcome::Succeeded(p)) => {
            out.status = Some(TestExecutionStatus::Succeeded);
            out.output = Some(
                std::str::from_utf8(p.original_bytes())
                    .unwrap_or("{}")
                    .to_owned(),
            );
        }
        Some(ExecutionOutcome::Failed(f)) => {
            out.status = Some(TestExecutionStatus::Failed);
            out.error = f.error().map(str::to_owned);
            out.cause = f.cause().map(str::to_owned);
        }
        _ => {
            out.status = Some(TestExecutionStatus::Failed);
            out.error = Some("States.Runtime".to_owned());
            out.cause = Some("TestState did not settle within single-state step limit".to_owned());
        }
    }
    Ok(out)
}

fn apply_simple_result_path(
    input: &serde_json::Value,
    result_path: Option<&str>,
    result: serde_json::Value,
) -> serde_json::Value {
    let Some(rp) = result_path else {
        return result;
    };
    if rp == "$" {
        return result;
    }
    if let Some(field) = rp.strip_prefix("$.")
        && !field.contains('.')
        && let Some(obj) = input.as_object()
    {
        let mut cloned = obj.clone();
        cloned.insert(field.to_owned(), result);
        return serde_json::Value::Object(cloned);
    }
    result
}
