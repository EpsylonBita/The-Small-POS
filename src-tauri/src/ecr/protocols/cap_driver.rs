//! CAP Driver file-queue protocol adapter.
//!
//! RBS/MAT CAP Driver is a Windows service supplied by the fiscal-device
//! vendor. POS applications place UTF-8 command files in its capture folder;
//! the service owns the authenticated TCP/UDP/serial connection to the
//! cashier. This adapter deliberately does not write CAP commands directly to
//! the device socket and never stores the cashier serial number or unlock key.
//! Those credentials remain in the vendor service configuration on the POS PC.

use crate::ecr::codepage::{decode_cp1253, encode_cp1253};
use crate::ecr::protocol::*;
use crate::ecr::transport::EcrTransport;
use chrono::Utc;
use serde_json::json;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tracing::info;

const DEFAULT_CAPTURE_PATH: &str = r"C:\Capture";
const DEFAULT_SERVICE_NAME: &str = "CapDriverSVC";
const DEFAULT_TRANSACTION_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 3_000;
const OUTPUT_SETTLE_MS: u64 = 500;
const POLL_INTERVAL_MS: u64 = 100;

/// Text encoding shared by the command files POS writes and the Output/log
/// files the vendor service writes back. It must match the CAP Driver installer
/// setting: the EMDI/Pegasus RBS integration guides configure the service for
/// ANSI 1253, while a service set to UTF-8 needs UTF-8 files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileEncoding {
    Utf8,
    Windows1253,
}

impl FileEncoding {
    fn parse(value: Option<String>) -> Result<Self, String> {
        let Some(raw) = value else {
            return Ok(Self::Utf8);
        };
        match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "utf-8" | "utf8" => Ok(Self::Utf8),
            "windows-1253" | "cp1253" | "1253" | "ansi" | "ansi-1253" | "greek" => {
                Ok(Self::Windows1253)
            }
            other => Err(format!(
                "Unsupported CAP file encoding '{other}'; use utf-8 or windows-1253"
            )),
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8 => text.as_bytes().to_vec(),
            Self::Windows1253 => encode_cp1253(text),
        }
    }

    fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
            Self::Windows1253 => decode_cp1253(bytes),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Utf8 => "utf-8",
            Self::Windows1253 => "windows-1253",
        }
    }
}

struct DriverCompletion {
    status: TransactionStatus,
    error: Option<String>,
    output: Option<String>,
    consumed: bool,
    /// The error was found in this command's own Output file or in log lines
    /// naming its command file, not only elsewhere in the shared log.
    error_correlated: bool,
}

/// Vendor-supplied CAP Driver adapter. The boxed transport is retained only to
/// satisfy the shared protocol lifecycle; CAP Driver itself owns the wire.
pub struct CapDriverProtocol {
    _transport: Box<dyn EcrTransport>,
    capture_path: PathBuf,
    output_path: PathBuf,
    service_name: String,
    host: Option<String>,
    port: Option<u16>,
    transaction_timeout_ms: u64,
    connect_timeout_ms: u64,
    cash_payment_code: u8,
    card_payment_code: u8,
    eft_pos_index: u8,
    /// Cashier payment number for gift card (voucher) tenders. No default:
    /// the store sets it from the cashier's payment table.
    voucher_payment_code: Option<u8>,
    require_service: bool,
    /// Probe the cashier ERP host/port over TCP during readiness. Off by
    /// default: the service may reach an RBS ELIO over UDP or a serial link,
    /// in which case a TCP probe fails while the vendor service works.
    probe_device_tcp: bool,
    /// Encoding of the command files and of the driver's Output/log files.
    file_encoding: FileEncoding,
    initialized: bool,
}

impl CapDriverProtocol {
    pub fn new(
        transport: Box<dyn EcrTransport>,
        config: &serde_json::Value,
        connection_details: &serde_json::Value,
    ) -> Result<Self, String> {
        let capture_path = string_setting(config, &["capturePath", "capture_path"])
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CAPTURE_PATH));
        let output_path = string_setting(config, &["outputPath", "output_path"])
            .map(PathBuf::from)
            .unwrap_or_else(|| capture_path.join("Output"));
        let service_name = string_setting(config, &["serviceName", "service_name"])
            .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string());
        let host = string_setting(connection_details, &["ip", "host", "hostname"]);
        let port = u64_setting(connection_details, &["port", "tcpPort", "tcp_port"])
            .and_then(|value| u16::try_from(value).ok())
            .filter(|value| *value > 0);
        let probe_device_tcp =
            bool_setting(config, &["probeDeviceTcp", "probe_device_tcp"]).unwrap_or(false);
        let file_encoding =
            FileEncoding::parse(string_setting(config, &["fileEncoding", "file_encoding"]))?;

        Ok(Self {
            _transport: transport,
            capture_path,
            output_path,
            service_name,
            host,
            port,
            transaction_timeout_ms: u64_setting(
                config,
                &["transactionTimeoutMs", "transaction_timeout_ms"],
            )
            .unwrap_or(DEFAULT_TRANSACTION_TIMEOUT_MS)
            .clamp(5_000, 300_000),
            connect_timeout_ms: u64_setting(config, &["connectTimeoutMs", "connect_timeout_ms"])
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT_MS)
                .clamp(250, 30_000),
            cash_payment_code: bounded_u8_setting(
                config,
                &["cashPaymentCode", "cash_payment_code"],
                1,
                1,
                20,
            ),
            card_payment_code: bounded_u8_setting(
                config,
                &["cardPaymentCode", "card_payment_code"],
                2,
                1,
                20,
            ),
            eft_pos_index: bounded_u8_setting(config, &["eftPosIndex", "eft_pos_index"], 1, 1, 99),
            voucher_payment_code: gift_voucher_payment_code(config)?,
            require_service: bool_setting(config, &["requireService", "require_service"])
                .unwrap_or(true),
            probe_device_tcp,
            file_encoding,
            initialized: false,
        })
    }

    fn check_readiness(&self) -> Result<(), String> {
        if !self.capture_path.is_dir() {
            return Err(format!(
                "CAP Driver capture folder does not exist: {}",
                self.capture_path.display()
            ));
        }
        if !self.output_path.is_dir() {
            return Err(format!(
                "CAP Driver output folder does not exist: {}",
                self.output_path.display()
            ));
        }
        if self.require_service && !service_is_running(&self.service_name)? {
            return Err(format!(
                "Windows service '{}' is not running",
                self.service_name
            ));
        }

        if !self.probe_device_tcp {
            return Ok(());
        }
        if let (Some(host), Some(port)) = (&self.host, self.port) {
            let target = format!("{host}:{port}");
            let addresses = target
                .to_socket_addrs()
                .map_err(|error| format!("Cannot resolve fiscal device {target}: {error}"))?;
            let timeout = Duration::from_millis(self.connect_timeout_ms);
            let mut last_error = None;
            for address in addresses {
                match TcpStream::connect_timeout(&address, timeout) {
                    Ok(stream) => {
                        drop(stream);
                        return Ok(());
                    }
                    Err(error) => last_error = Some(error.to_string()),
                }
            }
            return Err(format!(
                "Fiscal device {target} is not reachable: {}",
                last_error.unwrap_or_else(|| "no resolved address".to_string())
            ));
        }

        Ok(())
    }

    fn build_receipt_commands(&self, request: &TransactionRequest) -> Result<Vec<String>, String> {
        if request.transaction_type != TransactionType::FiscalReceipt {
            return Err("CAP Driver receipt builder requires fiscal_receipt".to_string());
        }
        if request.currency.to_uppercase() != "EUR" {
            return Err("CAP Driver supports EUR fiscal receipts only".to_string());
        }
        let fiscal = request
            .fiscal_data
            .as_ref()
            .ok_or("Fiscal receipt data is required")?;
        if fiscal.items.is_empty() {
            return Err("Fiscal receipt must contain at least one item".to_string());
        }
        if fiscal.payments.is_empty() {
            return Err("Fiscal receipt must contain at least one payment".to_string());
        }

        let mut commands = Vec::with_capacity(fiscal.items.len() * 2 + 4);
        let mut receipt_total = 0i64;

        for (index, item) in fiscal.items.iter().enumerate() {
            if !item.quantity.is_finite() || item.quantity <= 0.0 || item.quantity > 99_999.999 {
                return Err(format!("CAP item {index} has an invalid quantity"));
            }
            if item.unit_price <= 0 || item.unit_price > 99_999_999 {
                return Err(format!("CAP item {index} has an invalid unit price"));
            }
            if !item.tax_rate.is_finite() || !(0.0..=100.0).contains(&item.tax_rate) {
                return Err(format!("CAP item {index} has an invalid VAT rate"));
            }
            let department = item.department.ok_or_else(|| {
                format!(
                    "CAP item {index} tax code '{}' has no fiscal department mapping",
                    item.tax_code
                )
            })?;
            if department == 0 || department > 99 {
                return Err(format!("CAP item {index} has an invalid department"));
            }

            let discount = item.discount.unwrap_or(0);
            let gross = (item.quantity * item.unit_price as f64).round() as i64;
            if discount < 0 || discount >= gross {
                return Err(format!("CAP item {index} has an invalid discount"));
            }
            receipt_total = receipt_total
                .checked_add(gross - discount)
                .ok_or("Fiscal receipt total overflow")?;

            commands.push(format!(
                "SL/{}//{:.3}/{}/{}/{}",
                sanitize_field(&item.description, 40),
                item.quantity,
                cents_to_money(item.unit_price),
                department,
                format_decimal(item.tax_rate)
            ));
            if discount > 0 {
                commands.push(format!("DE/{}", cents_to_money(discount)));
            }
        }

        if let Some(order_id) = &request.order_id {
            commands.push(format!("CM/{}/", sanitize_field(order_id, 40)));
        }
        if let Some(comment) = &fiscal.receipt_comment {
            for line in comment.lines() {
                commands.push(format!("CM/{}/", sanitize_field(line, 40)));
            }
        }

        let payment_total = fiscal.payments.iter().try_fold(0i64, |total, payment| {
            if payment.amount <= 0 {
                return Err("CAP payment amount must be positive".to_string());
            }
            total
                .checked_add(payment.amount)
                .ok_or_else(|| "Fiscal payment total overflow".to_string())
        })?;
        if payment_total != request.amount || payment_total != receipt_total {
            return Err(format!(
                "CAP totals do not balance (items {receipt_total} cents, payments {payment_total} cents, request {} cents)",
                request.amount
            ));
        }

        let mut cash = None;
        let mut card = None;
        let mut gift = None;
        for payment in &fiscal.payments {
            match normalize_payment_method(&payment.method) {
                "cash" => {
                    if cash.replace(payment.amount).is_some() {
                        return Err("CAP Driver supports one cash payment entry".to_string());
                    }
                }
                "card" => {
                    if card.replace(payment.amount).is_some() {
                        return Err("CAP Driver supports one card payment entry".to_string());
                    }
                }
                "gift_card" => {
                    if gift.replace(payment.amount).is_some() {
                        return Err("CAP Driver supports one gift card payment entry".to_string());
                    }
                }
                _ => {
                    return Err(format!(
                        "CAP Driver does not support fiscal payment method '{}'",
                        payment.method
                    ))
                }
            }
        }

        if let Some(amount) = card {
            commands.push(format!(
                "LR/{}/{}/ΚΑΡΤΑ///{}/1/",
                self.card_payment_code,
                cents_to_money(amount),
                self.eft_pos_index
            ));
        }
        // Gift card value was already debited by the server. It is declared on
        // the cashier's voucher payment number: never LR (that starts an EFT
        // sale) and never the cash number.
        if let Some(amount) = gift {
            let code = self
                .voucher_payment_code
                .ok_or("CAP Driver has no gift card (voucher) payment number configured")?;
            // Payment 1 is the cashier's fixed cash number whatever cash code
            // the POS was given; gift value never posts as cash or card.
            if code == 1 || code == self.cash_payment_code || code == self.card_payment_code {
                return Err(format!(
                    "CAP payment number {code} is a cash or card payment; gift card value needs the cashier's voucher payment number"
                ));
            }
            commands.push(format!("CR/{code}/{}/ΔΩΡΟΚΑΡΤΑ", cents_to_money(amount)));
        }
        if cash.is_some() {
            commands.push(format!("CR/{}/0/ΜΕΤΡΗΤΑ", self.cash_payment_code));
        }

        Ok(commands)
    }

    fn submit_commands(
        &self,
        transaction_id: &str,
        commands: &[String],
        timeout_ms: u64,
    ) -> Result<DriverCompletion, String> {
        if commands.is_empty() {
            return Err("CAP command file cannot be empty".to_string());
        }
        let safe_id = sanitize_filename(transaction_id);
        let file_name = format!("pos-tauri-{safe_id}.txt");
        let pending_name = format!("pos-tauri-{safe_id}.pending");
        let command_path = self.capture_path.join(&file_name);
        let pending_path = self.capture_path.join(&pending_name);
        if command_path.exists() || pending_path.exists() {
            return Err(format!(
                "CAP command already exists for transaction {transaction_id}"
            ));
        }

        let log_path = self.capture_path.join("CapDriverSVC_log.txt");
        let log_offset = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
        let submitted_at = SystemTime::now();
        let body = self
            .file_encoding
            .encode(&format!("{}\r\n", commands.join("\r\n")));

        let mut file = File::create(&pending_path)
            .map_err(|error| format!("Create CAP command file: {error}"))?;
        file.write_all(&body)
            .map_err(|error| format!("Write CAP command file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("Flush CAP command file: {error}"))?;
        drop(file);
        fs::rename(&pending_path, &command_path)
            .map_err(|error| format!("Publish CAP command file: {error}"))?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if !command_path.exists() {
                thread::sleep(Duration::from_millis(OUTPUT_SETTLE_MS));
                let output = find_driver_output(&self.output_path, &file_name, submitted_at)
                    .and_then(|path| fs::read(path).ok())
                    .map(|bytes| self.file_encoding.decode(&bytes));
                let log_delta = read_log_delta(&log_path, log_offset)
                    .map(|bytes| self.file_encoding.decode(&bytes));
                let combined = [output.as_deref(), log_delta.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("\n");
                let error = classify_driver_error(&combined);
                let error_correlated = error.is_some()
                    && correlated_driver_error(output.as_deref(), log_delta.as_deref(), &file_name)
                        .is_some();
                return Ok(DriverCompletion {
                    status: if error.is_some() {
                        TransactionStatus::Error
                    } else {
                        TransactionStatus::Approved
                    },
                    error,
                    output,
                    consumed: true,
                    error_correlated,
                });
            }
            thread::sleep(Duration::from_millis(POLL_INTERVAL_MS));
        }

        // The service may consume the file on the timeout boundary. Check once
        // more, but never delete or resubmit an ambiguous command: it may still
        // commit on the cashier after the POS stops waiting.
        let consumed = !command_path.exists();
        let output = find_driver_output(&self.output_path, &file_name, submitted_at)
            .and_then(|path| fs::read(path).ok())
            .map(|bytes| self.file_encoding.decode(&bytes));
        let log_delta =
            read_log_delta(&log_path, log_offset).map(|bytes| self.file_encoding.decode(&bytes));
        let combined = [output.as_deref(), log_delta.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
        let error = classify_driver_error(&combined);
        let error_correlated = error.is_some()
            && correlated_driver_error(output.as_deref(), log_delta.as_deref(), &file_name)
                .is_some();
        Ok(DriverCompletion {
            status: if error.is_some() {
                TransactionStatus::Error
            } else {
                TransactionStatus::Timeout
            },
            error: error.or_else(|| {
                Some(
                    "CAP Driver completion is unknown; inspect the cashier and CAP log before retrying"
                        .to_string(),
                )
            }),
            output,
            consumed,
            error_correlated,
        })
    }

    fn response_from_completion(
        &self,
        request: &TransactionRequest,
        started_at: String,
        completion: DriverCompletion,
    ) -> TransactionResponse {
        let ambiguous = completion.status == TransactionStatus::Timeout;
        TransactionResponse {
            transaction_id: request.transaction_id.clone(),
            status: completion.status,
            authorization_code: None,
            terminal_reference: Some(format!(
                "pos-tauri-{}.txt",
                sanitize_filename(&request.transaction_id)
            )),
            fiscal_receipt_number: None,
            fiscal_z_number: None,
            card_type: None,
            card_last_four: None,
            entry_method: None,
            customer_receipt_lines: None,
            merchant_receipt_lines: None,
            error_message: completion.error,
            error_code: ambiguous.then(|| "CAP_COMPLETION_UNKNOWN".to_string()),
            raw_response: Some(json!({
                "adapter": "cap_driver",
                "commandConsumed": completion.consumed,
                "requiresReconciliation": ambiguous,
                "errorCorrelated": completion.error_correlated,
                "output": completion.output,
            })),
            started_at,
            completed_at: Utc::now().to_rfc3339(),
        }
    }

    /// Everything needed to recognise this receipt's own command, Output file
    /// and log lines after a restart, captured before the command is written.
    fn dispatch_correlation(&self, transaction_id: &str) -> Result<serde_json::Value, String> {
        let safe_id = sanitize_filename(transaction_id);
        if safe_id != transaction_id {
            return Err("The fiscal operation id is not a stable CAP file name".to_string());
        }
        let log_path = self.capture_path.join("CapDriverSVC_log.txt");
        let log_offset = fs::metadata(&log_path).map(|meta| meta.len()).unwrap_or(0);
        let submitted_floor_ms = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0);
        Ok(json!({
            "adapter": "cap_driver",
            "commandFile": format!("pos-tauri-{safe_id}.txt"),
            "pendingFile": format!("pos-tauri-{safe_id}.pending"),
            "capturePath": self.capture_path.to_string_lossy(),
            "outputPath": self.output_path.to_string_lossy(),
            "logPath": log_path.to_string_lossy(),
            "logOffset": log_offset,
            "submittedFloorMs": submitted_floor_ms,
            "fileEncoding": self.file_encoding.label(),
        }))
    }
}

/// The driver error attributable to this command: from its own Output file, or
/// from log lines naming its command file. An error elsewhere in the shared
/// log belongs to another command and proves nothing about this one.
fn correlated_driver_error(
    output: Option<&str>,
    log_delta: Option<&str>,
    file_name: &str,
) -> Option<String> {
    let stem = file_name.trim_end_matches(".txt");
    let own_lines = log_delta
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(stem))
        .collect::<Vec<_>>()
        .join("\n");
    let found = [output.unwrap_or_default(), own_lines.as_str()]
        .into_iter()
        .find_map(classify_driver_error);
    found
}

impl EcrProtocol for CapDriverProtocol {
    fn name(&self) -> &str {
        "CAP Driver"
    }

    fn initialize(&mut self) -> Result<(), String> {
        self.check_readiness()?;
        self.initialized = true;
        info!(
            capture_path = %self.capture_path.display(),
            file_encoding = self.file_encoding.label(),
            probe_device_tcp = self.probe_device_tcp,
            "CAP Driver fiscal adapter initialized"
        );
        Ok(())
    }

    fn process_transaction(
        &mut self,
        request: &TransactionRequest,
    ) -> Result<TransactionResponse, String> {
        if !self.initialized {
            return Err("CAP Driver adapter is not initialized".to_string());
        }
        let started_at = Utc::now().to_rfc3339();
        match request.transaction_type {
            TransactionType::FiscalReceipt => {
                let commands = self.build_receipt_commands(request)?;
                let completion = self.submit_commands(
                    &request.transaction_id,
                    &commands,
                    self.transaction_timeout_ms,
                )?;
                Ok(self.response_from_completion(request, started_at, completion))
            }
            TransactionType::FiscalZClose => {
                let completion = self.submit_commands(
                    &request.transaction_id,
                    &["ZZ/".to_string()],
                    self.transaction_timeout_ms,
                )?;
                Ok(self.response_from_completion(request, started_at, completion))
            }
            _ => Err(format!(
                "CAP Driver does not support {:?} through the fiscal-cashier adapter",
                request.transaction_type
            )),
        }
    }

    /// Every `submit_commands` error happens at or before the rename that
    /// publishes the command file, so only those refusals prove the register
    /// saw nothing; once published, the completion is reported as found.
    fn process_settled_receipt(
        &mut self,
        request: &TransactionRequest,
    ) -> Result<SettledDispatch, String> {
        if !self.initialized {
            return Ok(SettledDispatch::NotPublished(
                "CAP Driver adapter is not initialized".to_string(),
            ));
        }
        if request.transaction_type != TransactionType::FiscalReceipt {
            return Ok(SettledDispatch::NotPublished(format!(
                "CAP Driver settles only fiscal receipts, not {:?}",
                request.transaction_type
            )));
        }
        let started_at = Utc::now().to_rfc3339();
        let commands = match self.build_receipt_commands(request) {
            Ok(commands) => commands,
            Err(error) => return Ok(SettledDispatch::NotPublished(error)),
        };
        match self.submit_commands(
            &request.transaction_id,
            &commands,
            self.transaction_timeout_ms,
        ) {
            Ok(completion) => Ok(SettledDispatch::Completed(
                self.response_from_completion(request, started_at, completion),
            )),
            Err(error) => Ok(SettledDispatch::NotPublished(error)),
        }
    }

    fn cancel_transaction(&mut self) -> Result<(), String> {
        let id = format!("cancel-{}", uuid::Uuid::new_v4());
        let completion =
            self.submit_commands(&id, &["CL/".to_string()], self.transaction_timeout_ms)?;
        if completion.status == TransactionStatus::Approved {
            Ok(())
        } else {
            Err(completion
                .error
                .unwrap_or_else(|| "CAP receipt cancellation failed".to_string()))
        }
    }

    fn get_status(&mut self) -> Result<DeviceStatus, String> {
        match self.check_readiness() {
            Ok(()) => Ok(DeviceStatus {
                connected: true,
                ready: true,
                busy: false,
                error: None,
                firmware_version: None,
                serial_number: None,
                fiscal_receipt_counter: None,
                fiscal_z_counter: None,
            }),
            Err(error) => Ok(DeviceStatus {
                connected: false,
                ready: false,
                busy: false,
                error: Some(error),
                ..DeviceStatus::default()
            }),
        }
    }

    fn settlement(&mut self) -> Result<SettlementResult, String> {
        let id = format!("z-{}", uuid::Uuid::new_v4());
        let completion =
            self.submit_commands(&id, &["ZZ/".to_string()], self.transaction_timeout_ms)?;
        Ok(SettlementResult {
            success: completion.status == TransactionStatus::Approved,
            transaction_count: 0,
            total_amount: 0,
            z_number: None,
            error_message: completion.error,
            raw_response: Some(json!({
                "adapter": "cap_driver",
                "commandConsumed": completion.consumed,
                "output": completion.output,
            })),
        })
    }

    fn x_report(&mut self) -> Result<Option<String>, String> {
        let id = format!("x-{}", uuid::Uuid::new_v4());
        let completion =
            self.submit_commands(&id, &["XX/".to_string()], self.transaction_timeout_ms)?;
        if completion.status == TransactionStatus::Approved {
            Ok(completion.output)
        } else {
            Err(completion
                .error
                .unwrap_or_else(|| "CAP X-report failed".to_string()))
        }
    }

    fn abort(&mut self) -> Result<(), String> {
        // Do not delete an already-published command file: CAP Driver may have
        // consumed it and committed a fiscal receipt. The reconciliation guard
        // in checkout prevents blind retries after an ambiguous timeout.
        self.initialized = false;
        Ok(())
    }

    fn test_connection(&mut self) -> Result<bool, String> {
        self.check_readiness()?;
        // CAP Driver has no documented read-only status command. XX prints a
        // non-closing X report and is the least invasive documented command
        // that proves the service credentials, file queue, wire protocol, and
        // cashier all work. UI copy warns operators about this paper output.
        let id = format!("connection-test-{}", uuid::Uuid::new_v4());
        let completion =
            self.submit_commands(&id, &["XX/".to_string()], self.transaction_timeout_ms)?;
        match completion.status {
            TransactionStatus::Approved => Ok(true),
            _ => Err(completion
                .error
                .unwrap_or_else(|| "CAP Driver X-report handshake failed".to_string())),
        }
    }

    fn send_raw(&mut self, _data: &[u8]) -> Result<usize, String> {
        Err("CAP Driver accepts fiscal command files, not raw ESC/POS bytes".to_string())
    }

    fn gift_tender_codes(&self) -> Option<GiftTenderCodes> {
        Some(GiftTenderCodes {
            cash: self.cash_payment_code,
            card: self.card_payment_code,
            voucher: self.voucher_payment_code,
        })
    }

    fn fiscal_dispatch_correlation(
        &self,
        transaction_id: &str,
    ) -> Result<serde_json::Value, String> {
        self.dispatch_correlation(transaction_id)
    }
}

fn string_setting(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| value.get(*key))
        .find_map(|entry| entry.as_str())
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(ToOwned::to_owned)
}

fn u64_setting(value: &serde_json::Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .filter_map(|key| value.get(*key))
        .find_map(|entry| {
            entry
                .as_u64()
                .or_else(|| entry.as_str().and_then(|text| text.parse().ok()))
        })
}

fn bool_setting(value: &serde_json::Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .filter_map(|key| value.get(*key))
        .find_map(serde_json::Value::as_bool)
}

fn bounded_u8_setting(
    value: &serde_json::Value,
    keys: &[&str],
    fallback: u8,
    min: u8,
    max: u8,
) -> u8 {
    u64_setting(value, keys)
        .and_then(|entry| u8::try_from(entry).ok())
        .filter(|entry| (*entry >= min) && (*entry <= max))
        .unwrap_or(fallback)
}

fn service_is_running(service_name: &str) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("sc.exe")
            .args(["query", service_name])
            .output()
            .map_err(|error| format!("Query CAP Driver service: {error}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_uppercase();
        let stderr = String::from_utf8_lossy(&output.stderr).to_uppercase();
        Ok(output.status.success() && (stdout.contains("RUNNING") || stderr.contains("RUNNING")))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = service_name;
        Err("CAP Driver service integration is supported on Windows only".to_string())
    }
}

fn sanitize_field(value: &str, max_chars: usize) -> String {
    let replaced = value
        .chars()
        .map(|ch| {
            if ch == '/' || ch == '\r' || ch == '\n' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect::<String>();
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated = collapsed.chars().take(max_chars).collect::<String>();
    if truncated.is_empty() {
        "ITEM".to_string()
    } else {
        truncated
    }
}

fn sanitize_filename(value: &str) -> String {
    let sanitized = value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(80)
        .collect::<String>();
    if sanitized.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        sanitized
    }
}

fn cents_to_money(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, cents.unsigned_abs() % 100)
}

fn format_decimal(value: f64) -> String {
    let formatted = format!("{value:.3}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

pub(crate) fn normalize_payment_method(method: &str) -> &'static str {
    match method.trim().to_ascii_lowercase().as_str() {
        "cash" | "μετρητά" | "metrita" => "cash",
        "card" | "credit_card" | "debit_card" | "pos" | "eftpos" | "κάρτα" => "card",
        "gift_card" => "gift_card",
        _ => "unsupported",
    }
}

const VOUCHER_PAYMENT_CODE_KEYS: [&str; 4] = [
    "voucherPaymentCode",
    "voucher_payment_code",
    "giftCardPaymentCode",
    "gift_card_payment_code",
];

/// The configured CAP payment number for gift card (voucher) tenders, if any.
/// There is no default: a guessed number could post gift value as cash or card,
/// so it must be 1-20 and differ from the cash and card payment numbers.
pub fn gift_voucher_payment_code(config: &serde_json::Value) -> Result<Option<u8>, String> {
    let Some(raw) = VOUCHER_PAYMENT_CODE_KEYS
        .iter()
        .find_map(|key| config.get(*key))
        .filter(|value| {
            !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty())
        })
    else {
        return Ok(None);
    };
    let code = raw
        .as_u64()
        .or_else(|| raw.as_str().and_then(|text| text.trim().parse().ok()))
        .and_then(|value| u8::try_from(value).ok())
        .filter(|value| (1..=20).contains(value))
        .ok_or("The CAP gift card (voucher) payment number must be between 1 and 20")?;
    let cash = bounded_u8_setting(config, &["cashPaymentCode", "cash_payment_code"], 1, 1, 20);
    let card = bounded_u8_setting(config, &["cardPaymentCode", "card_payment_code"], 2, 1, 20);
    if code == cash || code == card {
        return Err(format!(
            "CAP payment number {code} is the cash or card payment; set the cashier's voucher payment number for gift cards"
        ));
    }
    Ok(Some(code))
}

/// Voucher number for an already-settled gift card receipt, read from the
/// exact settings the CAP adapter consumes (never connection details).
/// Payment 1 is the cashier's fixed cash number and is refused even when the
/// POS was given another cash code.
pub fn settled_gift_voucher_code(config: &serde_json::Value) -> Result<u8, String> {
    match gift_voucher_payment_code(config)? {
        None => Err(
            "Set the fiscal register's gift card (voucher) payment number before accepting gift cards"
                .to_string(),
        ),
        Some(1) => Err(
            "CAP payment number 1 is the cashier's cash payment; set the voucher payment number for gift cards"
                .to_string(),
        ),
        Some(code) => Ok(code),
    }
}

/// Outcome evidence for a settled gift card receipt, recovered from files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettledProbe {
    /// This receipt's own Output file exists and carries no driver error.
    Approved { output: String },
    /// This receipt's own Output or log lines carry a driver error.
    Failed { message: String },
    /// The command file still waits in the capture folder.
    Pending,
    /// No published command, Output file or log line of this receipt exists.
    NoTrace,
    /// Nothing authoritative proves the outcome either way.
    Unknown { reason: String },
}

/// Side-effect-free recovery for a settled gift card receipt. Reads only the
/// files named by the persisted correlation; never writes, deletes, resubmits
/// or sends a status command (`XX` would print an X report). The stem-prefix
/// Output fallback is not used: only this receipt's exact file counts.
pub fn probe_settled_receipt(correlation: &serde_json::Value) -> SettledProbe {
    let text = |key: &str| {
        correlation
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let (Some(command_file), Some(capture), Some(output_dir)) =
        (text("commandFile"), text("capturePath"), text("outputPath"))
    else {
        return SettledProbe::Unknown {
            reason: "The fiscal dispatch correlation is incomplete".to_string(),
        };
    };
    let Ok(encoding) = FileEncoding::parse(text("fileEncoding").map(str::to_string)) else {
        return SettledProbe::Unknown {
            reason: "The fiscal dispatch correlation has an unknown file encoding".to_string(),
        };
    };
    let capture = Path::new(capture);
    if capture.join(command_file).exists() {
        return SettledProbe::Pending;
    }
    let floor_ms = correlation
        .get("submittedFloorMs")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .saturating_sub(2_000);
    let floor = SystemTime::UNIX_EPOCH + Duration::from_millis(floor_ms);
    let output_path = Path::new(output_dir).join(command_file);
    let output = fs::metadata(&output_path)
        .ok()
        .filter(|meta| meta.is_file())
        .filter(|meta| meta.modified().is_ok_and(|modified| modified >= floor))
        .and_then(|_| fs::read(&output_path).ok())
        .map(|bytes| encoding.decode(&bytes));
    let stem = command_file.trim_end_matches(".txt");
    let log_lines = text("logPath")
        .and_then(|path| {
            let offset = correlation
                .get("logOffset")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            read_log_delta(Path::new(path), offset)
        })
        .map(|bytes| {
            encoding
                .decode(&bytes)
                .lines()
                .filter(|line| line.contains(stem))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let combined = format!("{}\n{log_lines}", output.as_deref().unwrap_or_default());
    if let Some(message) = classify_driver_error(&combined) {
        return SettledProbe::Failed { message };
    }
    if let Some(output) = output {
        return SettledProbe::Approved { output };
    }
    if log_lines.is_empty() {
        // A leftover `.pending` file was never published to the service.
        return SettledProbe::NoTrace;
    }
    SettledProbe::Unknown {
        reason: "The CAP log mentions this receipt but no Output file proves it".to_string(),
    }
}

fn find_driver_output(
    output_path: &Path,
    file_name: &str,
    submitted_at: SystemTime,
) -> Option<PathBuf> {
    let exact = output_path.join(file_name);
    if exact.is_file() {
        return Some(exact);
    }
    let stem = Path::new(file_name).file_stem()?.to_string_lossy();
    fs::read_dir(output_path)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(stem.as_ref())
        })
        .filter(|entry| {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .map(|modified| modified >= submitted_at)
                .unwrap_or(false)
        })
        .max_by_key(|entry| {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        })
        .map(|entry| entry.path())
}

fn read_log_delta(path: &Path, offset: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    if length <= offset {
        return None;
    }
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

fn classify_driver_error(text: &str) -> Option<String> {
    let normalized = text.to_ascii_lowercase();
    for marker in ["error 0x", "error: 0x"] {
        let mut remainder = normalized.as_str();
        while let Some(index) = remainder.find(marker) {
            let code_start = index + marker.len();
            let code = remainder
                .get(code_start..code_start + 2)
                .unwrap_or_default();
            if code != "00" {
                return Some(format!("CAP Driver reported device error 0x{code}"));
            }
            remainder = &remainder[code_start.saturating_add(2)..];
        }
    }
    if normalized.contains("receipt is canceled")
        || normalized.contains("payment failed")
        || normalized.contains("abort by user")
        || normalized.contains("fatal error")
    {
        return Some("CAP Driver rejected or cancelled the fiscal transaction".to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecr::transport::TransportState;

    struct NoopTransport;

    impl EcrTransport for NoopTransport {
        fn connect(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn disconnect(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn send(&mut self, _data: &[u8]) -> Result<usize, String> {
            Ok(0)
        }
        fn receive(&mut self, _timeout_ms: u64) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
        fn is_connected(&self) -> bool {
            false
        }
        fn state(&self) -> TransportState {
            TransportState::Disconnected
        }
        fn description(&self) -> String {
            "noop".to_string()
        }
    }

    fn adapter() -> CapDriverProtocol {
        CapDriverProtocol::new(
            Box::new(NoopTransport),
            &json!({
                "cashPaymentCode": 1,
                "cardPaymentCode": 2,
                "eftPosIndex": 1,
                "requireService": false,
            }),
            &json!({}),
        )
        .expect("CAP adapter with default settings")
    }

    fn adapter_with(
        config: serde_json::Value,
        details: serde_json::Value,
    ) -> Result<CapDriverProtocol, String> {
        CapDriverProtocol::new(Box::new(NoopTransport), &config, &details)
    }

    struct TempDirs {
        capture: PathBuf,
        output: PathBuf,
    }

    impl TempDirs {
        fn new(tag: &str) -> Self {
            let capture =
                std::env::temp_dir().join(format!("pos-tauri-cap-{tag}-{}", uuid::Uuid::new_v4()));
            let output = capture.join("Output");
            fs::create_dir_all(&output).expect("create temp CAP folders");
            Self { capture, output }
        }

        fn config(&self, extra: serde_json::Value) -> serde_json::Value {
            let mut config = json!({
                "capturePath": self.capture.to_string_lossy(),
                "outputPath": self.output.to_string_lossy(),
                "requireService": false,
                "cashPaymentCode": 1,
                "cardPaymentCode": 2,
                "eftPosIndex": 1,
            });
            if let (Some(base), Some(extra)) = (config.as_object_mut(), extra.as_object()) {
                for (key, value) in extra {
                    base.insert(key.clone(), value.clone());
                }
            }
            config
        }
    }

    impl Drop for TempDirs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.capture);
        }
    }

    /// Minimal in-process stand-in for CapDriverSVC: consumes the command
    /// file, writes an Output file plus a log line in the configured code
    /// page, then deletes the command exactly like the vendor service.
    fn spawn_fake_service(
        dirs: &TempDirs,
        encoding: FileEncoding,
        log_line: &'static str,
    ) -> thread::JoinHandle<Vec<u8>> {
        let capture = dirs.capture.clone();
        let output = dirs.output.clone();
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let command = fs::read_dir(&capture)
                    .ok()
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| {
                        path.extension().is_some_and(|ext| ext == "txt")
                            && path.file_name().is_some_and(|name| {
                                name.to_string_lossy().starts_with("pos-tauri-")
                            })
                    });
                if let Some(path) = command {
                    let bytes = fs::read(&path).expect("read command file");
                    let name = path.file_name().expect("command file name").to_owned();
                    let line = encoding.encode(&format!("{log_line}\r\n"));
                    fs::write(output.join(&name), &line).expect("write fake output");
                    let mut log = fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(capture.join("CapDriverSVC_log.txt"))
                        .expect("open fake log");
                    log.write_all(&line).expect("append fake log");
                    fs::remove_file(&path).expect("consume command file");
                    return bytes;
                }
                assert!(
                    Instant::now() < deadline,
                    "fake service never saw a command file"
                );
                thread::sleep(Duration::from_millis(20));
            }
        })
    }

    fn request(method: &str) -> TransactionRequest {
        TransactionRequest {
            transaction_id: "tx-1".to_string(),
            transaction_type: TransactionType::FiscalReceipt,
            amount: 1,
            currency: "EUR".to_string(),
            order_id: Some("ORDER/1".to_string()),
            tip_amount: None,
            original_transaction_id: None,
            fiscal_data: Some(FiscalReceiptData {
                items: vec![FiscalLineItem {
                    description: "POS/TAURI\nTEST".to_string(),
                    quantity: 1.0,
                    unit_price: 1,
                    tax_code: "A".to_string(),
                    tax_rate: 24.0,
                    department: Some(3),
                    discount: None,
                }],
                payments: vec![FiscalPayment {
                    method: method.to_string(),
                    amount: 1,
                }],
                operator_id: None,
                receipt_comment: None,
            }),
        }
    }

    #[test]
    fn card_remainder_after_a_partial_gift_charges_only_the_remainder() {
        let voucher = adapter_with(
            json!({ "requireService": false, "voucherPaymentCode": 5 }),
            json!({}),
        )
        .expect("adapter with voucher payment");
        let mut remainder = request("card");
        remainder.amount = 5;
        if let Some(fiscal) = remainder.fiscal_data.as_mut() {
            fiscal.items[0].unit_price = 5;
            fiscal.payments = vec![
                FiscalPayment {
                    method: "gift_card".to_string(),
                    amount: 2,
                },
                FiscalPayment {
                    method: "card".to_string(),
                    amount: 3,
                },
            ];
        }
        let commands = voucher.build_receipt_commands(&remainder).unwrap();
        let card: Vec<&String> = commands
            .iter()
            .filter(|command| command.starts_with("LR/"))
            .collect();
        assert_eq!(card.len(), 1, "{commands:?}");
        assert!(card[0].contains("/0.03/ΚΑΡΤΑ"), "{commands:?}");
        assert!(
            commands
                .iter()
                .any(|command| command == "CR/5/0.02/ΔΩΡΟΚΑΡΤΑ"),
            "{commands:?}"
        );
    }

    #[test]
    fn folio_register_preserves_nights_and_full_savings_alongside_order_id() {
        let rates = [13.0, 0.0].map(|rate| crate::ecr::protocol::TaxRateConfig {
            rate,
            code: rate.to_string(),
            label: rate.to_string(),
            department: Some(1),
        });
        for (discount, total) in [(1000, 9700), (10000, 700)] {
            let mut sale = request("cash");
            sale.amount = total;
            sale.fiscal_data = Some(crate::ecr::fiscal::build_folio_fiscal_data(
                &[
                    serde_json::json!({"description":"Room","quantity":2,"grossCents":10000-discount,
                        "rateBasisPoints":1300,"metadata":{"originalGrossCents":10000,"discountCents":discount}}),
                    serde_json::json!({"description":"Tax","quantity":1,"grossCents":700,"rateBasisPoints":0}),
                ],
                &[serde_json::json!({"status":"completed","method":"cash","amount":total/100})],
                total, &rates, None,
            ).unwrap());
            let commands = adapter().build_receipt_commands(&sale).unwrap();
            assert!(commands.iter().any(|c| c == "CM/ORDER 1/"));
            assert!(commands.iter().any(|c| c == "SL/Tax//1.000/7.00/1/0"));
            if discount == 1000 {
                assert!(
                    commands.iter().any(|c| c == "SL/Room//2.000/50.00/1/13"),
                    "{commands:?}"
                );
                assert!(commands.iter().any(|c| c == "DE/10.00"));
            } else {
                assert!(
                    commands.iter().any(|c| c == "CM/-100.00 2 x Room/"),
                    "{commands:?}"
                );
                assert!(!commands.iter().any(|c| c.starts_with("DE/")));
            }
        }
    }

    #[test]
    fn builds_official_cap_cash_example_shape() {
        let commands = adapter().build_receipt_commands(&request("cash")).unwrap();
        assert_eq!(
            commands,
            vec![
                "SL/POS TAURI TEST//1.000/0.01/3/24",
                "CM/ORDER 1/",
                "CR/1/0/ΜΕΤΡΗΤΑ",
            ]
        );
    }

    #[test]
    fn driver_errors_count_only_when_they_name_this_command() {
        let own = "pos-tauri-gift-fiscal-1.txt";
        let shared = "10:00 pos-tauri-other.txt error 0x0a\n10:01 pos-tauri-gift-fiscal-1.txt done";
        assert!(classify_driver_error(shared).is_some());
        assert_eq!(correlated_driver_error(None, Some(shared), own), None);
        assert!(correlated_driver_error(
            None,
            Some("10:02 pos-tauri-gift-fiscal-1.txt error 0x0a"),
            own
        )
        .is_some());
        assert!(correlated_driver_error(Some("error 0x0a"), None, own).is_some());
    }

    #[test]
    fn gift_card_uses_the_configured_voucher_payment_never_cash_or_eft() {
        let voucher = adapter_with(
            json!({ "requireService": false, "voucherPaymentCode": 5 }),
            json!({}),
        )
        .expect("adapter with voucher payment");
        let commands = voucher
            .build_receipt_commands(&request("gift_card"))
            .unwrap();
        assert_eq!(
            commands,
            vec![
                "SL/POS TAURI TEST//1.000/0.01/3/24",
                "CM/ORDER 1/",
                "CR/5/0.01/ΔΩΡΟΚΑΡΤΑ",
            ]
        );

        let mut mixed = request("cash");
        mixed.amount = 3;
        if let Some(fiscal) = mixed.fiscal_data.as_mut() {
            fiscal.items[0].unit_price = 3;
            fiscal.payments = vec![
                FiscalPayment {
                    method: "gift_card".to_string(),
                    amount: 2,
                },
                FiscalPayment {
                    method: "cash".to_string(),
                    amount: 1,
                },
            ];
        }
        let commands = voucher.build_receipt_commands(&mixed).unwrap();
        assert_eq!(
            commands[2..].to_vec(),
            vec![
                "CR/5/0.02/ΔΩΡΟΚΑΡΤΑ".to_string(),
                "CR/1/0/ΜΕΤΡΗΤΑ".to_string()
            ]
        );
        assert!(commands.iter().all(|command| !command.starts_with("LR/")));

        // Unconfigured, cash-number or card-number vouchers never carry gift.
        let error = adapter()
            .build_receipt_commands(&request("gift_card"))
            .unwrap_err();
        assert!(error.contains("voucher"));
        for code in [1, 2] {
            assert!(adapter_with(json!({ "voucherPaymentCode": code }), json!({})).is_err());
        }
        assert!(adapter()
            .build_receipt_commands(&request("giftcard_bank"))
            .is_err());
        assert_eq!(
            gift_voucher_payment_code(&json!({ "gift_card_payment_code": "7" })),
            Ok(Some(7))
        );
        assert_eq!(
            gift_voucher_payment_code(&json!({ "voucherPaymentCode": "" })),
            Ok(None)
        );
        assert!(gift_voucher_payment_code(&json!({ "voucherPaymentCode": 21 })).is_err());
    }

    #[test]
    fn builds_official_cap_eft_sale_shape() {
        let commands = adapter().build_receipt_commands(&request("card")).unwrap();
        assert_eq!(
            commands,
            vec![
                "SL/POS TAURI TEST//1.000/0.01/3/24",
                "CM/ORDER 1/",
                "LR/2/0.01/ΚΑΡΤΑ///1/1/",
            ]
        );
    }

    #[test]
    fn rejects_missing_department_mapping() {
        let mut request = request("cash");
        request.fiscal_data.as_mut().unwrap().items[0].department = None;
        let error = adapter().build_receipt_commands(&request).unwrap_err();
        assert!(error.contains("no fiscal department mapping"));
    }

    #[test]
    fn rejects_unbalanced_totals_before_publishing_file() {
        let mut request = request("cash");
        request.amount = 2;
        let error = adapter().build_receipt_commands(&request).unwrap_err();
        assert!(error.contains("totals do not balance"));
    }

    #[test]
    fn only_nonzero_driver_error_codes_fail() {
        assert_eq!(classify_driver_error("(SL)Error 0x00: OK"), None);
        assert_eq!(
            classify_driver_error("(LR)Error 0x42: EFTPOS Payment Failed"),
            Some("CAP Driver reported device error 0x42".to_string())
        );
    }

    #[test]
    fn file_encoding_setting_accepts_utf8_and_windows_1253_only() {
        assert_eq!(FileEncoding::parse(None).unwrap(), FileEncoding::Utf8);
        assert_eq!(
            FileEncoding::parse(Some("UTF-8".into())).unwrap(),
            FileEncoding::Utf8
        );
        assert_eq!(
            FileEncoding::parse(Some("windows-1253".into())).unwrap(),
            FileEncoding::Windows1253
        );
        assert_eq!(
            FileEncoding::parse(Some("cp1253".into())).unwrap(),
            FileEncoding::Windows1253
        );
        assert!(FileEncoding::parse(Some("latin1".into()))
            .unwrap_err()
            .contains("Unsupported CAP file encoding"));
        assert!(adapter_with(json!({ "fileEncoding": "latin1" }), json!({})).is_err());
    }

    #[test]
    fn windows_1253_command_files_carry_ansi_greek_payment_lines() {
        let adapter = adapter_with(
            json!({ "fileEncoding": "windows-1253", "requireService": false }),
            json!({}),
        )
        .unwrap();
        let commands = adapter.build_receipt_commands(&request("card")).unwrap();
        let bytes = adapter.file_encoding.encode(&commands.join("\r\n"));
        // ΚΑΡΤΑ in Windows-1253 is CA C1 D1 D4 C1, never the UTF-8 CE 9A ... run.
        assert!(bytes
            .windows(5)
            .any(|w| w == [0xCA, 0xC1, 0xD1, 0xD4, 0xC1]));
        assert!(!bytes.windows(2).any(|w| w == [0xCE, 0x9A]));

        let utf8 = adapter_with(json!({ "requireService": false }), json!({})).unwrap();
        assert!(utf8
            .file_encoding
            .encode("ΚΑΡΤΑ")
            .starts_with(&[0xCE, 0x9A]));
    }

    #[test]
    fn readiness_skips_the_tcp_probe_unless_explicitly_enabled() {
        let dirs = TempDirs::new("probe");
        // Reserve a loopback port and release it so nothing listens there.
        let closed_port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            listener.local_addr().expect("loopback addr").port()
        };
        let details = json!({ "ip": "127.0.0.1", "port": closed_port });

        let mut quiet = adapter_with(dirs.config(json!({})), details.clone()).unwrap();
        assert_eq!(
            quiet.initialize(),
            Ok(()),
            "probe off: a closed port must not block readiness"
        );

        let mut probing =
            adapter_with(dirs.config(json!({ "probeDeviceTcp": true })), details).unwrap();
        let error = probing.initialize().unwrap_err();
        assert!(error.contains("not reachable"), "probe on: {error}");
    }

    #[test]
    fn approved_completion_decodes_windows_1253_output_and_log() {
        let dirs = TempDirs::new("approve");
        let mut adapter = adapter_with(
            dirs.config(json!({ "fileEncoding": "windows-1253" })),
            json!({}),
        )
        .unwrap();
        adapter.initialize().unwrap();
        let service =
            spawn_fake_service(&dirs, FileEncoding::Windows1253, "(LR)Error 0x00: OK ΚΑΡΤΑ");

        let response = adapter.process_transaction(&request("card")).unwrap();
        let consumed = service.join().unwrap();

        assert_eq!(response.status, TransactionStatus::Approved);
        assert!(
            consumed
                .windows(5)
                .any(|w| w == [0xCA, 0xC1, 0xD1, 0xD4, 0xC1]),
            "the service must receive ANSI 1253 bytes"
        );
        let output = response
            .raw_response
            .and_then(|raw| {
                raw.get("output")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .expect("driver output captured");
        assert!(
            output.contains("ΚΑΡΤΑ"),
            "output must be decoded from Windows-1253, got {output:?}"
        );
    }

    #[test]
    fn driver_error_in_windows_1253_log_fails_the_transaction() {
        let dirs = TempDirs::new("decline");
        let mut adapter = adapter_with(
            dirs.config(json!({ "fileEncoding": "windows-1253" })),
            json!({}),
        )
        .unwrap();
        adapter.initialize().unwrap();
        let service = spawn_fake_service(
            &dirs,
            FileEncoding::Windows1253,
            "(LR)Error 0x42: EFTPOS Payment Failed ΑΠΟΡΡΙΨΗ",
        );

        let response = adapter.process_transaction(&request("card")).unwrap();
        service.join().unwrap();

        assert_eq!(response.status, TransactionStatus::Error);
        assert_eq!(
            response.error_message.as_deref(),
            Some("CAP Driver reported device error 0x42")
        );
    }

    #[test]
    fn settled_gift_voucher_refuses_fixed_cash_one_and_actual_cash_or_card_codes() {
        // Payment 1 is the cashier's fixed cash number even when the POS was
        // given another cash code: the adapter still connects, never emits it.
        let moved_cash = adapter_with(
            json!({ "requireService": false, "cashPaymentCode": 3, "voucherPaymentCode": 1 }),
            json!({}),
        )
        .expect("legacy configuration still connects");
        let error = moved_cash
            .build_receipt_commands(&request("gift_card"))
            .unwrap_err();
        assert!(error.contains("voucher payment number"), "{error}");
        assert!(settled_gift_voucher_code(
            &json!({ "cashPaymentCode": 3, "voucherPaymentCode": 1 })
        )
        .is_err());
        assert!(settled_gift_voucher_code(&json!({})).is_err());
        assert!(settled_gift_voucher_code(&json!({ "voucherPaymentCode": 2 })).is_err());
        assert!(settled_gift_voucher_code(&json!({ "voucherPaymentCode": 21 })).is_err());
        assert!(settled_gift_voucher_code(
            &json!({ "connectionDetails": { "voucherPaymentCode": 7 } })
        )
        .is_err());
        assert_eq!(
            settled_gift_voucher_code(&json!({ "giftCardPaymentCode": "7" })),
            Ok(7)
        );

        let voucher = adapter_with(
            json!({ "requireService": false, "voucherPaymentCode": 7 }),
            json!({}),
        )
        .unwrap();
        assert_eq!(
            voucher.gift_tender_codes(),
            Some(GiftTenderCodes {
                cash: 1,
                card: 2,
                voucher: Some(7)
            })
        );
        let commands = voucher
            .build_receipt_commands(&request("gift_card"))
            .unwrap();
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.starts_with("CR/"))
                .count(),
            1
        );
        assert_eq!(
            commands.last().map(String::as_str),
            Some("CR/7/0.01/ΔΩΡΟΚΑΡΤΑ")
        );
        assert!(commands.iter().all(|command| !command.starts_with("LR/")));
    }

    #[test]
    fn settled_probe_reads_only_this_receipts_files_and_never_mutates_them() {
        let dirs = TempDirs::new("probe-settled");
        let adapter =
            adapter_with(dirs.config(json!({ "voucherPaymentCode": 7 })), json!({})).unwrap();
        assert!(adapter
            .fiscal_dispatch_correlation("bad id/with slash")
            .is_err());
        let correlation = adapter
            .fiscal_dispatch_correlation("gift-fiscal-probe1")
            .unwrap();
        assert_eq!(
            correlation["commandFile"],
            "pos-tauri-gift-fiscal-probe1.txt"
        );
        assert_eq!(probe_settled_receipt(&correlation), SettledProbe::NoTrace);

        let command = dirs.capture.join("pos-tauri-gift-fiscal-probe1.txt");
        fs::write(&command, "SL/X//1.000/0.01/3/24\r\n").unwrap();
        assert_eq!(probe_settled_receipt(&correlation), SettledProbe::Pending);
        assert!(command.exists(), "the probe never deletes or resubmits");
        fs::remove_file(&command).unwrap();

        // Another receipt's error in the shared log is not this outcome.
        fs::write(
            dirs.capture.join("CapDriverSVC_log.txt"),
            "pos-tauri-other.txt (LR)Error 0x42: EFTPOS Payment Failed\r\n",
        )
        .unwrap();
        assert_eq!(probe_settled_receipt(&correlation), SettledProbe::NoTrace);

        let output = dirs.output.join("pos-tauri-gift-fiscal-probe1.txt");
        fs::write(&output, "(CR)Error 0x00: OK\r\n").unwrap();
        assert!(matches!(
            probe_settled_receipt(&correlation),
            SettledProbe::Approved { .. }
        ));
        assert!(output.exists());

        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(dirs.capture.join("CapDriverSVC_log.txt"))
            .unwrap();
        log.write_all(b"pos-tauri-gift-fiscal-probe1.txt (CR)Error 0x41: paper\r\n")
            .unwrap();
        drop(log);
        assert!(matches!(
            probe_settled_receipt(&correlation),
            SettledProbe::Failed { .. }
        ));
        assert!(matches!(
            probe_settled_receipt(&json!({ "commandFile": "x" })),
            SettledProbe::Unknown { .. }
        ));
    }
}
