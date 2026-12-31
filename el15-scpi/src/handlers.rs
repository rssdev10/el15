//! SCPI command dispatcher. Maps a subset of the RIGOL DL3000 command tree
//! onto EL15 BT operations.

use alientek_el15::{build_set_setpoint_cmd, Mode, CMD_LOAD_OFF, CMD_LOAD_ON};

use crate::state::{Refused, ScpiError, SharedState};

const IDN: &str = "RIGOL TECHNOLOGIES,DL3021A,EL15-BRIDGE,01.00";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdKind {
    Query,
    Write,
    Both,
}

pub struct Dispatched {
    pub reply: Option<String>,
    pub kind: CmdKind,
    pub head: String,
}

pub async fn dispatch(state: &SharedState, line: &str) -> Vec<Dispatched> {
    // SCPI allows multiple commands per line separated by ';'.
    let mut out = Vec::new();
    for raw in line.split(';') {
        let cmd = raw.trim();
        if cmd.is_empty() {
            continue;
        }
        let is_query = cmd.contains('?');
        let (head, args) = split_head_args(cmd);
        let head_norm = normalise_head(&head);
        let reply = handle(state, &head_norm, args, is_query).await;
        out.push(Dispatched {
            reply,
            kind: if is_query { CmdKind::Query } else { CmdKind::Write },
            head: head_norm,
        });
    }
    out
}

fn split_head_args(cmd: &str) -> (String, &str) {
    match cmd.find(|c: char| c.is_whitespace()) {
        Some(i) => (cmd[..i].to_string(), cmd[i..].trim()),
        None => (cmd.to_string(), ""),
    }
}

/// Strip trailing `?`, lowercase, expand short forms (`MEAS:VOLT` ==
/// `MEASure:VOLTage`). DL3000 manual uses standard SCPI casing rules.
fn normalise_head(h: &str) -> String {
    h.trim_end_matches('?').to_uppercase()
}

async fn handle(state: &SharedState, head: &str, args: &str, is_query: bool) -> Option<String> {
    match head {
        // -------- Common (IEEE 488.2) --------
        "*IDN" if is_query => Some(IDN.to_string()),
        "*RST" => None,
        "*CLS" => {
            state.clear_errors().await;
            None
        }
        "*OPC" if is_query => Some("1".to_string()),
        "*OPC" => None,
        "SYST:ERR" | "SYSTEM:ERROR" if is_query => Some(state.pop_error().await.to_string()),
        "SYST:VERS" | "SYSTEM:VERSION" if is_query => Some("1999.0".to_string()),

        // -------- Function / mode --------
        // SOUR:FUNC {CURR|VOLT|RES|POW}
        "SOUR:FUNC" | "SOURCE:FUNCTION" => {
            if is_query {
                let m = state.snapshot().await.last_mode;
                Some(scpi_func(m).to_string())
            } else if let Some(mode) = parse_mode(args) {
                send_mode(state, mode).await;
                None
            } else {
                state.push_error(ScpiError::ILLEGAL_PARAMETER).await;
                state.set_refused(Some(Refused::Function)).await;
                None
            }
        }

        // -------- Setpoints --------
        // SOUR:CURR {value}
        "SOUR:CURR" | "SOURCE:CURRENT" | "SOUR:CURR:LEV:IMM" => {
            handle_setpoint(state, Mode::CC, args, is_query).await
        }
        "SOUR:VOLT" | "SOURCE:VOLTAGE" | "SOUR:VOLT:LEV:IMM" => {
            handle_setpoint(state, Mode::CV, args, is_query).await
        }
        "SOUR:RES" | "SOURCE:RESISTANCE" => {
            handle_setpoint(state, Mode::CR, args, is_query).await
        }
        "SOUR:POW" | "SOURCE:POWER" => {
            handle_setpoint(state, Mode::CP, args, is_query).await
        }

        // -------- Input on/off --------
        "SOUR:INP:STAT" | "SOURCE:INPUT:STATE" | "INP" | "INPUT" => {
            if is_query {
                let on = state.snapshot().await.status.load_on;
                Some(if on { "1".into() } else { "0".into() })
            } else {
                let on = parse_on_off(args);
                // Off always passes.
                if on && state.refused().await.is_some() {
                    tracing::warn!("SCPI load on refused: the last setting was rejected");
                    state.push_error(ScpiError::SETTINGS_CONFLICT).await;
                    return None;
                }
                let bytes = if on { CMD_LOAD_ON } else { CMD_LOAD_OFF };
                if let Some(d) = state.snapshot().await.device {
                    let _ = d.send(&bytes).await;
                }
                None
            }
        }

        // -------- Measurements --------
        "MEAS:VOLT" | "MEASURE:VOLTAGE" | "MEAS:VOLT:DC" if is_query => {
            Some(format!("{:.6}", state.snapshot().await.status.voltage))
        }
        "MEAS:CURR" | "MEASURE:CURRENT" | "MEAS:CURR:DC" if is_query => {
            Some(format!("{:.6}", state.snapshot().await.status.current))
        }
        "MEAS:POW" | "MEASURE:POWER" | "MEAS:POW:DC" if is_query => {
            Some(format!("{:.6}", state.snapshot().await.status.power))
        }
        "MEAS:RES" | "MEASURE:RESISTANCE" if is_query => {
            let s = state.snapshot().await;
            let r = if s.status.current.abs() > 1e-6 {
                s.status.voltage / s.status.current
            } else {
                f32::INFINITY
            };
            Some(format!("{:.6}", r))
        }

        // Status / fan / temp passthroughs.
        "SYST:TEMP" if is_query => Some(format!("{:.3}", state.snapshot().await.status.temperature)),
        "SYST:FAN" if is_query => Some(format!("{}", state.snapshot().await.status.fan_speed)),

        // -------- CAP mode measurements --------
        "MEAS:CAP" | "MEASURE:CAPACITY" if is_query => {
            Some(format!("{:.6}", state.snapshot().await.status.capacity_ah))
        }
        "MEAS:DCHT" | "MEASURE:DISCHARGINGTIME" if is_query => {
            Some(format!("{}", state.snapshot().await.status.runtime_s))
        }
        "MEAS:ENER" | "MEASURE:ENERGY" if is_query => {
            Some(format!("{:.6}", state.snapshot().await.status.energy_wh))
        }

        // -------- DCR mode measurement --------
        "MEAS:DCR" | "MEASURE:DCR" if is_query => {
            Some(format!("{:.6}", dcr_ohms(&state.snapshot().await.status)))
        }

        _ if is_query => Some("-113,\"Undefined header\"".to_string()),
        _ => None,
    }
}

/// The last DCR result in Ohms, the SCPI base unit; the device reports milliohms.
fn dcr_ohms(status: &alientek_el15::Status) -> f32 {
    status.dcr_mohm / 1000.0
}

async fn handle_setpoint(state: &SharedState, mode: Mode, args: &str, is_query: bool) -> Option<String> {
    if is_query {
        let s = state.snapshot().await;
        let v = match mode {
            Mode::CC => s.setpoint_cc,
            Mode::CV => s.setpoint_cv,
            Mode::CR => s.setpoint_cr,
            Mode::CP => s.setpoint_cp,
            _ => 0.0,
        };
        return Some(format!("{:.6}", v));
    }

    let Some(value) = args.split_whitespace().next().and_then(|s| s.parse::<f32>().ok()) else {
        tracing::warn!("SCPI setpoint is not a number: {args:?}");
        state.push_error(ScpiError::DATA_TYPE).await;
        state.set_refused(Some(Refused::Setpoint(mode))).await;
        return None;
    };
    // A value outside the mode's range never reaches the device (or the stored state).
    let frame = match build_set_setpoint_cmd(mode, value) {
        Ok(frame) => frame,
        Err(e) => {
            tracing::warn!("SCPI setpoint rejected: {e}");
            state.push_error(ScpiError::OUT_OF_RANGE).await;
            state.set_refused(Some(Refused::Setpoint(mode))).await;
            return None;
        }
    };
    let _settings = state.lock_settings().await;
    if let Some(d) = state.snapshot().await.device {
        // The device applies the value to whatever mode it is in: 10 meant as Ohms would
        // become 10 A. So send it only once the device reports the right mode.
        let error = if state.device_mode() != Some(mode) && !state.switch_mode(&*d, mode).await {
            Some(ScpiError::SETTINGS_CONFLICT)
        } else if !d.send(&frame).await {
            Some(ScpiError::HARDWARE)
        } else {
            None
        };
        if let Some(error) = error {
            tracing::warn!("SCPI setpoint not applied: {error}");
            state.push_error(error).await;
            state.set_refused(Some(Refused::Setpoint(mode))).await;
            return None;
        }
    } else {
        state.set_mode(mode).await;
    }
    state.set_setpoint(mode, value).await;
    state.set_refused(None).await;
    None
}

async fn send_mode(state: &SharedState, mode: Mode) {
    let _settings = state.lock_settings().await;
    if let Some(d) = state.snapshot().await.device {
        if !state.switch_mode(&*d, mode).await {
            tracing::warn!("SCPI mode change to {mode} refused by the device");
            state.push_error(ScpiError::SETTINGS_CONFLICT).await;
            state.set_refused(Some(Refused::Function)).await;
            return;
        }
    } else {
        state.set_mode(mode).await;
    }
    // Choosing the mode again does not correct its refused setpoint.
    if state.refused().await != Some(Refused::Setpoint(mode)) {
        state.set_refused(None).await;
    }
}

fn parse_mode(arg: &str) -> Option<Mode> {
    let arg = arg.trim().trim_matches('"').to_uppercase();
    match arg.as_str() {
        "CURR" | "CURRENT" | "CC" => Some(Mode::CC),
        "VOLT" | "VOLTAGE" | "CV" => Some(Mode::CV),
        "RES" | "RESISTANCE" | "CR" => Some(Mode::CR),
        "POW" | "POWER" | "CP" => Some(Mode::CP),
        "CAP" | "CAPACITY" => Some(Mode::CAP),
        "DCR" => Some(Mode::DCR),
        _ => None,
    }
}

fn parse_on_off(arg: &str) -> bool {
    matches!(arg.trim().to_uppercase().as_str(), "1" | "ON" | "TRUE")
}

fn scpi_func(mode: Mode) -> &'static str {
    match mode {
        Mode::CC => "CURR",
        Mode::CV => "VOLT",
        Mode::CR => "RES",
        Mode::CP => "POW",
        Mode::CAP => "CAP",
        Mode::DCR => "DCR",
        _ => "CURR",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dcr_is_reported_in_ohms() {
        // 173.15 mΩ, as the device reported for a Li-ion cell.
        let status = alientek_el15::Status { dcr_mohm: 173.15, ..Default::default() };
        assert!((dcr_ohms(&status) - 0.17315).abs() < 1e-6);
    }

    const NO_ERROR: &str = "0,\"No error\"";
    const CONFLICT: &str = "-221,\"Settings conflict\"";

    /// Send `line` and return the reply of its last command.
    async fn run(state: &SharedState, line: &str) -> Option<String> {
        dispatch(state, line).await.pop().and_then(|d| d.reply)
    }

    async fn next_error(state: &SharedState) -> String {
        run(state, "SYST:ERR?").await.unwrap()
    }

    /// Behaves like firmware 1.7: a mode change is refused while the load is on, but a
    /// setpoint is applied to whatever mode the device is in.
    struct SimDevice {
        state: SharedState,
        status: std::sync::Mutex<alientek_el15::Status>,
    }

    impl SimDevice {
        async fn attach(mode: Mode, load_on: bool) -> (SharedState, std::sync::Arc<Self>) {
            let state = SharedState::default();
            let status = alientek_el15::Status {
                mode_byte: mode as u8,
                load_on,
                setpoint: 1.0,
                ..Default::default()
            };
            let sim = std::sync::Arc::new(Self { state: state.clone(), status: status.into() });
            state.set_link(Some(sim.clone())).await;
            (state, sim)
        }

        fn now(&self) -> (Option<Mode>, f32, bool) {
            let s = self.status.lock().unwrap();
            (s.mode(), s.setpoint, s.load_on)
        }
    }

    impl crate::state::Link for SimDevice {
        fn send<'a>(&'a self, f: &'a [u8]) -> futures::future::BoxFuture<'a, bool> {
            let mut s = self.status.lock().unwrap();
            match f[3] {
                0x03 if !s.load_on => s.mode_byte = f[5],
                0x04 => s.setpoint = f32::from_le_bytes([f[5], f[6], f[7], f[8]]),
                0x09 => s.load_on = f[5] & 4 != 0,
                _ => {}
            }
            Box::pin(async { true })
        }

        fn poll(&self) -> futures::future::BoxFuture<'_, bool> {
            let status = self.status.lock().unwrap().clone();
            Box::pin(async move {
                self.state.update_status(status).await;
                true
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ohms_never_become_amps_while_the_load_is_on() {
        // The second line leaves no time for a status packet between the commands.
        for (load_on, line) in [(true, "SOUR:RES 10"), (false, "SOUR:CURR 1;INP ON;SOUR:RES 10")] {
            let (state, sim) = SimDevice::attach(Mode::CC, load_on).await;
            run(&state, line).await;
            assert_eq!(sim.now(), (Some(Mode::CC), 1.0, true), "{line}");
            assert_eq!(next_error(&state).await, CONFLICT);
            assert_eq!(run(&state, "SOUR:FUNC?").await.unwrap(), "CURR");
            assert_eq!(run(&state, "SOUR:RES?").await.unwrap(), "0.500000");

            // Switched off, the same command works and the load may go on again.
            run(&state, "INP OFF;SOUR:RES 10;INP ON").await;
            assert_eq!(sim.now(), (Some(Mode::CR), 10.0, true), "{line}");
            assert_eq!(next_error(&state).await, NO_ERROR);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_mode_change_is_not_assumed() {
        let (state, sim) = SimDevice::attach(Mode::CC, true).await;
        // Taking the new mode for granted here would let the setpoint through.
        run(&state, "SOUR:FUNC RES;SOUR:RES 10").await;
        assert_eq!(sim.now(), (Some(Mode::CC), 1.0, true));
        assert_eq!(next_error(&state).await, CONFLICT);
    }

    #[tokio::test(start_paused = true)]
    async fn the_setpoint_of_the_active_mode_changes_with_the_load_on() {
        let (state, sim) = SimDevice::attach(Mode::CC, true).await;
        run(&state, "SOUR:CURR 2").await;
        assert_eq!(sim.now(), (Some(Mode::CC), 2.0, true));
        assert_eq!(next_error(&state).await, NO_ERROR);
    }

    #[tokio::test]
    async fn a_refused_setpoint_is_reported_and_blocks_load_on() {
        for (cmd, error) in [
            ("SOUR:CURR 99", "-222,\"Data out of range\""),
            ("SOUR:RES 0", "-222,\"Data out of range\""),
            ("SOUR:CURR nan", "-222,\"Data out of range\""),
            ("SOUR:CURR abc", "-104,\"Data type error\""),
            ("SOUR:CURR", "-104,\"Data type error\""),
        ] {
            let state = SharedState::default();
            run(&state, cmd).await;
            assert_eq!(next_error(&state).await, error, "{cmd}");
            assert_eq!(next_error(&state).await, NO_ERROR, "{cmd}");
            run(&state, "INP ON").await;
            assert_eq!(next_error(&state).await, CONFLICT, "{cmd}");
            // Switching off is never refused, and a refused value is not stored.
            run(&state, "INP OFF").await;
            assert_eq!(next_error(&state).await, NO_ERROR, "{cmd}");
            assert_eq!(run(&state, "SOUR:CURR?").await.unwrap(), "12.000000");
        }
    }

    #[tokio::test]
    async fn load_on_works_again_once_the_setting_is_corrected() {
        let state = SharedState::default();
        // Neither clearing the errors nor choosing the same mode corrects the value.
        run(&state, "SOUR:CURR 99;*CLS;SOUR:FUNC CURR").await;
        assert_eq!(next_error(&state).await, NO_ERROR);
        run(&state, "INP ON").await;
        assert_eq!(next_error(&state).await, CONFLICT);

        run(&state, "SOUR:CURR 1.5;INP ON").await;
        assert_eq!(next_error(&state).await, NO_ERROR);

        run(&state, "SOUR:CURR 99;*CLS;SOUR:FUNC RES;INP ON").await;
        assert_eq!(next_error(&state).await, NO_ERROR);
    }

    #[tokio::test]
    async fn an_unknown_function_blocks_load_on() {
        let state = SharedState::default();
        run(&state, "SOUR:FUNC FOO").await;
        assert_eq!(next_error(&state).await, "-224,\"Illegal parameter value\"");
        run(&state, "INP ON").await;
        assert_eq!(next_error(&state).await, CONFLICT);
        run(&state, "SOUR:FUNC CURR;INP ON").await;
        assert_eq!(next_error(&state).await, NO_ERROR);
    }

    #[tokio::test]
    async fn the_error_queue_is_bounded() {
        let state = SharedState::default();
        for _ in 0..40 {
            run(&state, "SOUR:CURR 99").await;
        }
        let mut errors = Vec::new();
        while let Some(e) = run(&state, "SYST:ERR?").await.filter(|e| e != NO_ERROR) {
            errors.push(e);
        }
        assert_eq!(errors.len(), 16);
        assert_eq!(errors.last().unwrap(), "-350,\"Queue overflow\"");
    }
}
