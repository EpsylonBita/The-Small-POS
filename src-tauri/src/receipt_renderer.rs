use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use chrono::DateTime;
use font8x8::UnicodeFonts;
use image::{GrayImage, Luma};
use serde::{Deserialize, Serialize};
use std::io::Cursor;

use crate::driver_collections::DriverCollections;
use crate::escpos::{EscPosBuilder, PaperWidth};
use crate::receipt_font::ReceiptFont;

pub const RECEIPT_LAYOUT_REVISION: &str = "2026-11-12-r20";

pub fn layout_revision() -> &'static str {
    RECEIPT_LAYOUT_REVISION
}

const NOTO_SERIF_REGULAR_TTF: &[u8] = include_bytes!("../assets/fonts/NotoSerif-Regular.ttf");
const NOTO_SERIF_BOLD_TTF: &[u8] = include_bytes!("../assets/fonts/NotoSerif-Bold.ttf");

// Faithful platform-slip assets (1-bit, thermal-ready). Logos sourced from the
// platforms' public marks; icons mirror the efood slip's header glyphs.
const EFOOD_LOGO_PNG: &[u8] = include_bytes!("../assets/platform/efood-logo.png");
const WOLT_LOGO_PNG: &[u8] = include_bytes!("../assets/platform/wolt-logo.png");
// Official geometry: https://box.gr/assets/images/logo/logo.svg (12 Nov 2026).
// Thermal palette only: orange background -> white, dark mark -> black.
const BOX_LOGO_PNG: &[u8] = include_bytes!("../assets/platform/box-logo.png");
const PLATFORM_ICON_HOME_PNG: &[u8] = include_bytes!("../assets/platform/icon-home.png");
const PLATFORM_ICON_CHECK_PNG: &[u8] = include_bytes!("../assets/platform/icon-check.png");
const PLATFORM_ICON_MONEY_PNG: &[u8] = include_bytes!("../assets/platform/icon-money.png");

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReceiptTemplate {
    Classic,
    Modern,
}

impl ReceiptTemplate {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("classic") => Self::Classic,
            _ => Self::Modern,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandProfile {
    FullStyle,
    SafeText,
}

impl CommandProfile {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("safe_text") => Self::SafeText,
            _ => Self::FullStyle,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FontType {
    A,
    B,
}

impl FontType {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("b") => Self::B,
            _ => Self::A,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LayoutDensity {
    Compact,
    Balanced,
    Spacious,
}

impl LayoutDensity {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("balanced") => Self::Balanced,
            Some("spacious") => Self::Spacious,
            _ => Self::Compact,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HeaderEmphasis {
    Normal,
    Strong,
}

impl HeaderEmphasis {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("normal") => Self::Normal,
            _ => Self::Strong,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClassicCustomerRenderMode {
    Text,
    RasterExact,
}

impl ClassicCustomerRenderMode {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("raster_exact") => Self::RasterExact,
            _ => Self::Text,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptEmulationMode {
    Auto,
    Escpos,
    StarLine,
}

impl ReceiptEmulationMode {
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("escpos") => Self::Escpos,
            Some("star_line") => Self::StarLine,
            _ => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReceiptCustomizationLine {
    pub name: String,
    #[serde(default)]
    pub quantity: f64,
    #[serde(default)]
    pub is_without: bool,
    #[serde(default)]
    pub is_little: bool,
    #[serde(default)]
    pub price: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReceiptItem {
    #[serde(default)]
    pub vat_letter: Option<String>,
    pub name: String,
    pub quantity: f64,
    pub total: f64,
    #[serde(default)]
    pub category_name: Option<String>,
    #[serde(default)]
    pub subcategory_name: Option<String>,
    #[serde(default)]
    pub category_path: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub customizations: Vec<ReceiptCustomizationLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TotalsLine {
    pub label: String,
    pub amount: f64,
    #[serde(default)]
    pub emphasize: bool,
    #[serde(default)]
    pub discount_percent: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PaymentLine {
    pub label: String,
    pub amount: f64,
    #[serde(default)]
    pub detail: Option<String>,
}

fn receipt_item_amount(item: &ReceiptItem, amount: String) -> String {
    item.vat_letter
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|letter| format!("{amount} {letter}"))
        .unwrap_or(amount)
}

pub const PAYMENT_DETAIL_AMOUNT_UNKNOWN: &str = "__amount_unknown__";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdjustmentLine {
    pub label: String,
    pub amount: f64,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeliverySlipMode {
    #[default]
    DeliveryOrder,
    AssignDriver,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OrderReceiptDoc {
    #[serde(default)]
    pub vat_legend: Vec<String>,
    #[serde(default)]
    pub currency: Option<String>,
    pub order_id: String,
    pub order_number: String,
    pub order_type: String,
    #[serde(default)]
    pub status: String,
    pub created_at: String,
    #[serde(default)]
    pub table_number: Option<String>,
    #[serde(default)]
    pub customer_name: Option<String>,
    #[serde(default)]
    pub customer_phone: Option<String>,
    #[serde(default)]
    pub delivery_address: Option<String>,
    #[serde(default)]
    pub delivery_city: Option<String>,
    #[serde(default)]
    pub delivery_postal_code: Option<String>,
    #[serde(default)]
    pub delivery_floor: Option<String>,
    #[serde(default)]
    pub name_on_ringer: Option<String>,
    #[serde(default)]
    pub driver_id: Option<String>,
    #[serde(default)]
    pub driver_name: Option<String>,
    #[serde(default)]
    pub delivery_slip_mode: DeliverySlipMode,
    #[serde(default)]
    pub items: Vec<ReceiptItem>,
    #[serde(default)]
    pub totals: Vec<TotalsLine>,
    #[serde(default)]
    pub payments: Vec<PaymentLine>,
    #[serde(default)]
    pub adjustments: Vec<AdjustmentLine>,
    #[serde(default)]
    pub masked_card: Option<String>,
    #[serde(default)]
    pub order_notes: Vec<String>,
    /// Legacy metadata can supply a platform comment on the ordinary layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform_comment_note_count: Option<usize>,
    #[serde(default, skip_serializing_if = "disabled_flag")]
    pub preserve_box_customer_notes: bool,
    /// Wolt can omit recipient fields. Older imports can be recognized for print
    /// presentation while retaining their original layout and payment banner.
    #[serde(default, skip_serializing_if = "disabled_flag")]
    pub compact_wolt_contact: bool,
    /// Set by order_completed_receipt / order_canceled_receipt entity types.
    /// When Some, a status banner is rendered at the top of the receipt.
    #[serde(default)]
    pub status_label: Option<String>,
    /// Cancellation reason shown under the CANCELED banner.
    #[serde(default)]
    pub cancellation_reason: Option<String>,
    /// THE-434 v2: present on food-delivery platform orders — switches the
    /// thermal receipt to the faithful platform slip layout (modeled on the
    /// founder's real efood slip, order #4579, 27/08/2026).
    #[serde(default)]
    pub platform_slip: Option<PlatformSlipInfo>,
    /// Founder 07/09: a kiosk order's customer receipt leads with the
    /// customer's own details (name + phone, and the full address on
    /// delivery) instead of the internal «Kiosk context/source» routing
    /// lines. Set only by `build_order_receipt_doc` for orders whose
    /// ghost_metadata carries a `kiosk` object; every other slip is untouched.
    #[serde(default)]
    pub kiosk_slip: bool,
}

/// Raw platform facts for the faithful slip — labels are the renderer's job
/// (it owns the language), so this carries data, not translations.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlatformSlipInfo {
    /// Plugin id, e.g. "efood" — printed as the big wordmark.
    pub plugin: String,
    /// The platform's long order code (ΚΩΔΙΚΟΣ ΠΑΡΑΓΓΕΛΙΑΣ, printed at the foot).
    #[serde(default)]
    pub external_order_id: Option<String>,
    /// The rider-facing 4-digit code, printed huge (`#4579`).
    #[serde(default)]
    pub short_code: Option<String>,
    /// Classified payment method from the ingest ("cash" / "online" / "card").
    #[serde(default)]
    pub payment_method: Option<String>,
    #[serde(default)]
    pub prepaid: bool,
    /// "platform_delivery" = the platform's rider carries it; anything else is
    /// the store's own driver.
    #[serde(default)]
    pub delivery_provider: Option<String>,
    /// Customer notes precede any till-added notes, such as the VAT sale channel.
    #[serde(
        default,
        alias = "box_customer_note_count",
        skip_serializing_if = "Option::is_none"
    )]
    pub platform_customer_note_count: Option<usize>,
    #[serde(default)]
    pub is_test: bool,
    /// RFC3339 of the promised pickup/ready moment (accept time + the prep
    /// minutes the store gave) — the time the efood slip headlines.
    #[serde(default)]
    pub ready_at: Option<String>,
}

impl PlatformSlipInfo {
    fn is_box(&self) -> bool {
        crate::box_slip::is_box(&self.plugin, "")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct KitchenTicketDoc {
    pub order_id: String,
    pub order_number: String,
    pub order_type: String,
    pub created_at: String,
    #[serde(default)]
    pub table_number: Option<String>,
    #[serde(default)]
    pub delivery_address: Option<String>,
    #[serde(default)]
    pub delivery_notes: Option<String>,
    #[serde(default)]
    pub special_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "disabled_flag")]
    pub preserve_box_customer_notes: bool,
    #[serde(default)]
    pub delivery_city: Option<String>,
    #[serde(default)]
    pub delivery_postal_code: Option<String>,
    #[serde(default)]
    pub delivery_floor: Option<String>,
    #[serde(default)]
    pub name_on_ringer: Option<String>,
    #[serde(default)]
    pub driver_name: Option<String>,
    #[serde(default)]
    pub customer_name: Option<String>,
    #[serde(default)]
    pub customer_phone: Option<String>,
    #[serde(default)]
    pub items: Vec<ReceiptItem>,
}

/// Strict, amount-free repair intake print contract.  The shape intentionally
/// cannot carry diagnosis, private notes, full device identifiers, addresses,
/// payment data or fiscal authority evidence.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RepairIntakeDoc {
    pub projection_source: String,
    pub projection_version: i64,
    pub projected_at: String,
    pub repair_id: String,
    pub repair_number: String,
    #[serde(default)]
    pub customer_display_name: Option<String>,
    pub safe_device_label: String,
    #[serde(default)]
    pub masked_identifier: Option<String>,
    pub received_at: String,
    #[serde(default)]
    pub due_at: Option<String>,
    pub branch_name: String,
    #[serde(default)]
    pub branch_contact: Option<String>,
}

/// Compact repair label uses the same deliberately bounded safe projection.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RepairLabelDoc {
    pub projection_source: String,
    pub projection_version: i64,
    pub projected_at: String,
    pub repair_id: String,
    pub repair_number: String,
    #[serde(default)]
    pub customer_display_name: Option<String>,
    pub safe_device_label: String,
    #[serde(default)]
    pub masked_identifier: Option<String>,
    pub received_at: String,
    #[serde(default)]
    pub due_at: Option<String>,
    pub branch_name: String,
    #[serde(default)]
    pub branch_contact: Option<String>,
}

/// Invoice with the customer's details for a paid sale (founder, 03/12/2026). The rows
/// are laid out once by `shared/pos/sale-invoice.ts` (`saleInvoiceRows`) from the
/// invoice the server issued, and frozen with the print job: this renderer only
/// prints them, so Android, Windows and the admin print the same document.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaleInvoiceDoc {
    pub invoice_id: String,
    pub invoice_number: String,
    pub rows: Vec<SaleInvoiceRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum SaleInvoiceRow {
    Title {
        text: String,
    },
    Center {
        text: String,
        #[serde(default)]
        bold: bool,
    },
    Text {
        text: String,
        #[serde(default)]
        bold: bool,
    },
    Pair {
        label: String,
        value: String,
        #[serde(default)]
        bold: bool,
    },
    Rule,
}

const SALE_INVOICE_MAX_ROWS: usize = 400;
const SALE_INVOICE_MAX_TEXT: usize = 240;

fn sanitize_sale_invoice_text(value: &str) -> Result<String, String> {
    // Keep leading spaces (indented sub-rows); fold control characters and runs.
    let leading = value.chars().take_while(|ch| *ch == ' ').count().min(4);
    let cleaned = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.chars().count() > SALE_INVOICE_MAX_TEXT {
        return Err("invoice print text is too long".to_string());
    }
    Ok(format!("{}{}", " ".repeat(leading), cleaned))
}

/// The frozen invoice as it may print: bounded, no control characters, a title and a number.
pub fn normalize_sale_invoice_doc(doc: &SaleInvoiceDoc) -> Result<SaleInvoiceDoc, String> {
    let invoice_id = doc.invoice_id.trim();
    let invoice_number = sanitize_sale_invoice_text(&doc.invoice_number)?;
    if invoice_id.is_empty() || invoice_id.len() > 64 || invoice_number.trim().is_empty() {
        return Err("invoice print identity is invalid".to_string());
    }
    if doc.rows.is_empty() || doc.rows.len() > SALE_INVOICE_MAX_ROWS {
        return Err("invoice print rows are invalid".to_string());
    }
    let rows = doc
        .rows
        .iter()
        .map(|row| {
            Ok(match row {
                SaleInvoiceRow::Title { text } => SaleInvoiceRow::Title {
                    text: sanitize_sale_invoice_text(text)?,
                },
                SaleInvoiceRow::Center { text, bold } => SaleInvoiceRow::Center {
                    text: sanitize_sale_invoice_text(text)?,
                    bold: *bold,
                },
                SaleInvoiceRow::Text { text, bold } => SaleInvoiceRow::Text {
                    text: sanitize_sale_invoice_text(text)?,
                    bold: *bold,
                },
                SaleInvoiceRow::Pair { label, value, bold } => SaleInvoiceRow::Pair {
                    label: sanitize_sale_invoice_text(label)?,
                    value: sanitize_sale_invoice_text(value)?,
                    bold: *bold,
                },
                SaleInvoiceRow::Rule => SaleInvoiceRow::Rule,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    if !rows
        .iter()
        .any(|row| matches!(row, SaleInvoiceRow::Title { text } if !text.trim().is_empty()))
    {
        return Err("invoice print has no title".to_string());
    }
    Ok(SaleInvoiceDoc {
        invoice_id: invoice_id.to_string(),
        invoice_number,
        rows,
    })
}

fn sanitize_repair_print_text(value: &str, max_len: usize) -> Result<String, String> {
    let cleaned = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() || cleaned.chars().count() > max_len {
        return Err("repair print field length is invalid".to_string());
    }
    let lowered = cleaned.to_lowercase();
    if lowered
        .split(|ch: char| !ch.is_alphanumeric())
        .any(|token| matches!(token, "pin" | "password" | "cvv" | "pan"))
    {
        return Err("prohibited repair print content".to_string());
    }
    Ok(cleaned)
}

fn normalize_optional_repair_print_text(
    value: Option<&str>,
    max_len: usize,
) -> Result<Option<String>, String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| sanitize_repair_print_text(value, max_len))
        .transpose()
}

fn validate_repair_projection_header(
    source: &str,
    version: i64,
    projected_at: &str,
) -> Result<(), String> {
    if source != "repair_authorized_projection_v1" || version <= 0 {
        return Err("repair print projection is not server-authoritative".to_string());
    }
    DateTime::parse_from_rfc3339(projected_at)
        .map_err(|_| "repair print projection timestamp is invalid".to_string())?;
    Ok(())
}

fn validate_repair_number(value: &str) -> bool {
    let parts = value.split('-').collect::<Vec<_>>();
    (parts.len() == 4
        && parts[0] == "R"
        && (1..=12).contains(&parts[1].len())
        && parts[1]
            .chars()
            .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
        && parts[2].len() == 2
        && parts[2].chars().all(|ch| ch.is_ascii_digit())
        && parts[3].len() == 6
        && parts[3].chars().all(|ch| ch.is_ascii_digit()))
        || (parts.len() == 4
            && parts[0] == "R"
            && parts[1] == "OFF"
            && parts[2].len() == 4
            && parts[2]
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
            && parts[3].len() == 6
            && parts[3]
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit()))
}

fn validate_masked_identifier(value: &str) -> bool {
    let mut parts = value.split_whitespace().collect::<Vec<_>>();
    if matches!(
        parts
            .first()
            .map(|value| value.to_ascii_uppercase())
            .as_deref(),
        Some("IMEI" | "SERIAL")
    ) {
        parts.remove(0);
    }
    if parts.len() != 2
        || !(2..=4).contains(&parts[1].len())
        || !parts[1].chars().all(|ch| ch.is_ascii_alphanumeric())
    {
        return false;
    }
    let mask = parts[0].chars().collect::<Vec<_>>();
    mask.len() == 4 && mask.iter().all(|ch| matches!(ch, '*' | '•'))
}

pub(crate) fn normalize_repair_intake_doc(
    doc: &RepairIntakeDoc,
) -> Result<RepairIntakeDoc, String> {
    validate_repair_projection_header(
        &doc.projection_source,
        doc.projection_version,
        &doc.projected_at,
    )?;
    let repair_id = sanitize_repair_print_text(&doc.repair_id, 36)?;
    let parsed_id = uuid::Uuid::parse_str(&repair_id)
        .map_err(|_| "repair print repair id is invalid".to_string())?;
    if repair_id.len() != 36 || parsed_id.hyphenated().to_string() != repair_id.to_ascii_lowercase()
    {
        return Err("repair print repair id is invalid".to_string());
    }
    let repair_number = sanitize_repair_print_text(&doc.repair_number, 32)?;
    if !validate_repair_number(&repair_number) {
        return Err("repair print repair number is invalid".to_string());
    }
    DateTime::parse_from_rfc3339(&doc.received_at)
        .map_err(|_| "repair print received timestamp is invalid".to_string())?;
    if let Some(due_at) = doc.due_at.as_deref() {
        DateTime::parse_from_rfc3339(due_at)
            .map_err(|_| "repair print due timestamp is invalid".to_string())?;
    }
    let masked_identifier =
        normalize_optional_repair_print_text(doc.masked_identifier.as_deref(), 24)?;
    if masked_identifier
        .as_deref()
        .is_some_and(|value| !validate_masked_identifier(value))
    {
        return Err("repair print identifier is not masked".to_string());
    }
    Ok(RepairIntakeDoc {
        projection_source: doc.projection_source.clone(),
        projection_version: doc.projection_version,
        projected_at: doc.projected_at.clone(),
        repair_id,
        repair_number,
        customer_display_name: normalize_optional_repair_print_text(
            doc.customer_display_name.as_deref(),
            120,
        )?,
        safe_device_label: sanitize_repair_print_text(&doc.safe_device_label, 160)?,
        masked_identifier,
        received_at: doc.received_at.clone(),
        due_at: doc.due_at.clone(),
        branch_name: sanitize_repair_print_text(&doc.branch_name, 120)?,
        branch_contact: normalize_optional_repair_print_text(doc.branch_contact.as_deref(), 80)?,
    })
}

pub(crate) fn normalize_repair_label_doc(doc: &RepairLabelDoc) -> Result<RepairLabelDoc, String> {
    let intake = normalize_repair_intake_doc(&RepairIntakeDoc {
        projection_source: doc.projection_source.clone(),
        projection_version: doc.projection_version,
        projected_at: doc.projected_at.clone(),
        repair_id: doc.repair_id.clone(),
        repair_number: doc.repair_number.clone(),
        customer_display_name: doc.customer_display_name.clone(),
        safe_device_label: doc.safe_device_label.clone(),
        masked_identifier: doc.masked_identifier.clone(),
        received_at: doc.received_at.clone(),
        due_at: doc.due_at.clone(),
        branch_name: doc.branch_name.clone(),
        branch_contact: doc.branch_contact.clone(),
    })?;
    Ok(RepairLabelDoc {
        projection_source: intake.projection_source,
        projection_version: intake.projection_version,
        projected_at: intake.projected_at,
        repair_id: intake.repair_id,
        repair_number: intake.repair_number,
        customer_display_name: intake.customer_display_name,
        safe_device_label: intake.safe_device_label,
        masked_identifier: intake.masked_identifier,
        received_at: intake.received_at,
        due_at: intake.due_at,
        branch_name: intake.branch_name,
        branch_contact: intake.branch_contact,
    })
}

fn code39_width_pattern(ch: char) -> Option<&'static str> {
    Some(match ch {
        '0' => "000110100",
        '1' => "100100001",
        '2' => "001100001",
        '3' => "101100000",
        '4' => "000110001",
        '5' => "100110000",
        '6' => "001110000",
        '7' => "000100101",
        '8' => "100100100",
        '9' => "001100100",
        'A' => "100001001",
        'B' => "001001001",
        'C' => "101001000",
        'D' => "000011001",
        'E' => "100011000",
        'F' => "001011000",
        'G' => "000001101",
        'H' => "100001100",
        'I' => "001001100",
        'J' => "000011100",
        'K' => "100000011",
        'L' => "001000011",
        'M' => "101000010",
        'N' => "000010011",
        'O' => "100010010",
        'P' => "001010010",
        'Q' => "000000111",
        'R' => "100000110",
        'S' => "001000110",
        'T' => "000010110",
        'U' => "110000001",
        'V' => "011000001",
        'W' => "111000000",
        'X' => "010010001",
        'Y' => "110010000",
        'Z' => "011010000",
        '-' => "010000101",
        '*' => "010010100",
        _ => return None,
    })
}

fn repair_code39_pattern(repair_id: &str) -> Result<Vec<bool>, String> {
    uuid::Uuid::parse_str(repair_id).map_err(|_| "repair barcode id is invalid".to_string())?;
    let payload = format!("*REPAIR-{}*", repair_id.to_ascii_uppercase());
    let mut modules = Vec::new();
    for ch in payload.chars() {
        let widths = code39_width_pattern(ch).ok_or("unsupported repair barcode character")?;
        for (index, width) in widths.bytes().enumerate() {
            let is_bar = index % 2 == 0;
            let module_width = if width == b'1' { 3 } else { 1 };
            modules.extend(std::iter::repeat(is_bar).take(module_width));
        }
        modules.push(false);
    }
    Ok(modules)
}

fn repair_barcode_svg(repair_id: &str) -> Result<String, String> {
    let modules = repair_code39_pattern(repair_id)?;
    let data = format!("repair:{repair_id}");
    let mut bars = String::new();
    for (x, is_bar) in modules.iter().enumerate() {
        if *is_bar {
            bars.push_str(&format!(
                "<rect x=\"{}\" y=\"0\" width=\"1\" height=\"36\"/>",
                x
            ));
        }
    }
    Ok(format!(
        "<svg data-repair-barcode=\"{}\" viewBox=\"0 0 {} 36\" role=\"img\" aria-label=\"Repair barcode\">{}</svg>",
        esc(&data), modules.len(), bars
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverDeliveryLine {
    pub order_number: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_order_label: Option<String>,
    #[serde(default)]
    pub delivery_address: Option<String>,
    pub total_amount: f64,
    pub payment_method: String,
    pub cash_collected: f64,
    pub delivery_fee: f64,
    pub tip_amount: f64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StaffPayoutLine {
    pub staff_name: String,
    pub role_type: String,
    pub amount: f64,
}

/// One gift-bound original's confirmed canonical close (`gift_closing_v1`
/// proof / frozen `gift_close_report_v1` row). Integer cents, formatted only
/// at render time and always with this original's own currency code.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GiftCloseDrawerLine {
    #[serde(default)]
    pub staff_name: Option<String>,
    pub currency: String,
    pub ordinary_expected_cents: i64,
    pub gift_liability_cash_cents: i64,
    pub expected_cents: i64,
    pub counted_cents: i64,
    pub variance_cents: i64,
    #[serde(default)]
    pub canonical_closed_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ShiftCheckoutDoc {
    #[serde(default)]
    pub currency: Option<String>,
    pub shift_id: String,
    pub role_type: String,
    pub staff_name: String,
    pub terminal_name: String,
    pub check_in: String,
    pub check_out: String,
    pub orders_count: i64,
    pub sales_amount: f64,
    #[serde(
        default,
        rename = "netCollections",
        skip_serializing_if = "Option::is_none"
    )]
    pub net_collections: Option<serde_json::Value>,
    pub total_expenses: f64,
    pub cash_refunds: f64,
    pub opening_amount: f64,
    #[serde(default)]
    pub cash_sales: f64,
    #[serde(default)]
    pub card_sales: f64,
    #[serde(default)]
    pub cash_drops: f64,
    #[serde(default)]
    pub driver_cash_given: f64,
    #[serde(default)]
    pub driver_cash_returned: f64,
    #[serde(default)]
    pub staff_payouts_total: f64,
    #[serde(default)]
    pub staff_payout_lines: Vec<StaffPayoutLine>,
    #[serde(default)]
    pub expense_lines: Vec<ZReportExpenseEntry>,
    #[serde(default)]
    pub transferred_staff_count: i64,
    #[serde(default)]
    pub transferred_staff_returns: f64,
    #[serde(default)]
    pub expected_amount: Option<f64>,
    #[serde(default)]
    pub closing_amount: Option<f64>,
    #[serde(default)]
    pub variance_amount: Option<f64>,
    #[serde(default)]
    pub driver_deliveries: Vec<DriverDeliveryLine>,
    /// What a driver's deliveries brought in.
    #[serde(default)]
    pub(crate) driver_collections: DriverCollections,
    #[serde(default)]
    pub total_tips: f64,
    #[serde(default)]
    pub tips_received: f64,
    #[serde(default)]
    pub amount_to_return: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) driver_kept_tip_lines: Vec<crate::shifts::DriverKeptTipLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) driver_drawer_payout: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) waiter_kept_tips: Option<crate::kept_tips::Snapshot>,
    #[serde(default)]
    pub gift_close: Option<GiftCloseDrawerLine>,
}

/// The money of one driver's checkout. Their slip and their part of the Z
/// print it through the same rows ([`driver_checkout_rows`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DriverCheckoutFigures {
    pub(crate) collections: DriverCollections,
    pub opening_amount: f64,
    pub total_expenses: f64,
    pub kept_tips: f64,
    pub amount_to_return: f64,
    /// Paid to the driver from the drawer, in place of a return.
    pub drawer_payout: Option<f64>,
    pub actual_returned: Option<f64>,
    pub variance: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZReportStaffEntry {
    pub name: String,
    pub role: String,
    pub check_in: Option<String>,
    pub check_out: Option<String>,
    pub order_count: i64,
    pub cash_amount: f64,
    pub card_amount: f64,
    #[serde(default)]
    pub twint_amount: f64,
    pub total_amount: f64,
    pub opening_cash: f64,
    pub staff_payment: f64,
    #[serde(default)]
    pub tips_received: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_kept_tips: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_drawer_payout: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) waiter_kept_tips: Option<crate::kept_tips::Snapshot>,
    #[serde(
        default,
        rename = "netCollections",
        skip_serializing_if = "Option::is_none"
    )]
    pub net_collections: Option<serde_json::Value>,
    /// A driver's checkout. A Z closed before it was stored has none and
    /// prints as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_checkout: Option<DriverCheckoutFigures>,
}

/// One phone shift of the unit in the Z staff section (founder rule
/// 13/10/2026: phones hand over to the Main), from the stored Z's
/// `phoneShifts`. A figure the Z did not record is `None` and prints no row.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZReportPhoneShiftEntry {
    pub name: String,
    pub role: String,
    /// The phone's name, else its terminal id.
    pub phone: String,
    #[serde(default)]
    pub check_in: Option<String>,
    #[serde(default)]
    pub check_out: Option<String>,
    #[serde(default)]
    pub order_count: Option<i64>,
    #[serde(default)]
    pub sales_total: Option<f64>,
    #[serde(default)]
    pub cash_sales: Option<f64>,
    #[serde(default)]
    pub card_sales: Option<f64>,
    #[serde(default)]
    pub counted_cash: Option<f64>,
    #[serde(default)]
    pub expected_cash: Option<f64>,
    #[serde(default)]
    pub cash_variance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kept_tips: Option<crate::kept_tips::Snapshot>,
    #[serde(default)]
    pub handover: String,
}

/// One stylist's tips in the Z (`staffTips`, salon 21/10/2026), printed
/// under "Tips by staff" only when the amount is not zero.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZReportStaffTipEntry {
    #[serde(default)]
    pub staff_id: String,
    pub staff_name: String,
    pub amount: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZReportExpenseEntry {
    pub reason: String,
    #[serde(default)]
    pub expense_type: String,
    pub amount: f64,
    #[serde(default)]
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZReportStaffPaymentEntry {
    pub staff_name: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub reason: String,
    pub amount: f64,
    #[serde(default)]
    pub created_at: Option<String>,
}

/// Per-platform Z line (founder request 01/09/2026): orders the platform's
/// own rider carried show count + amount (bank-settled money), orders the
/// store's own driver carried split into the cash/card actually collected and
/// the money the customer paid the platform online.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZReportPlatformEntry {
    pub platform: String,
    #[serde(default)]
    pub fleet_orders: i64,
    #[serde(default)]
    pub fleet_amount: f64,
    #[serde(default)]
    pub vendor_orders: i64,
    #[serde(default)]
    pub vendor_cash: f64,
    #[serde(default)]
    pub vendor_card: f64,
    /// `None` in a Z closed before this was stored: it prints as it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_online: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ZReportDoc {
    #[serde(default)]
    pub discarded_corrections: Vec<serde_json::Value>,
    #[serde(default)]
    pub vat_breakdown: serde_json::Value,
    #[serde(default)]
    pub hotel_report: serde_json::Value,
    #[serde(default)]
    pub tender_reconciliation: serde_json::Value,
    #[serde(default)]
    pub currency: Option<String>,
    pub report_id: String,
    pub report_date: String,
    pub generated_at: String,
    pub shift_ref: String,
    #[serde(default)]
    pub shift_count: Option<i64>,
    pub terminal_name: String,
    pub total_orders: i64,
    pub gross_sales: f64,
    /// The VAT of the day's orders (`sales.taxTotal`): since 21/10/2026 the
    /// sum of each order's stored VAT, whatever its slip printed. Zero on a
    /// store whose orders carry no VAT and on reports stored before
    /// 14/10/2026: the Z then prints no VAT line.
    #[serde(default)]
    pub tax_total: f64,
    pub net_sales: f64,
    pub cash_sales: f64,
    /// Cash sales recorded by the physical till. Unlike `cash_sales`, this
    /// excludes delivery cash collected in driver wallets.
    #[serde(default)]
    pub drawer_cash_sales: Option<f64>,
    pub card_sales: f64,
    #[serde(default)]
    pub twint_sales: f64,
    #[serde(default)]
    pub twint_payment_count: i64,
    #[serde(default)]
    pub twint_plugin_enabled: Option<bool>,
    #[serde(default)]
    pub delivery_module_enabled: Option<bool>,
    /// Tables module at Z time (`presentation.tablesModuleEnabled`). `None`
    /// on reports stored before 13/10/2026: dine-in then prints as before.
    #[serde(default)]
    pub tables_module_enabled: Option<bool>,
    /// THE-437: platform-held money — prepaid online platform orders.
    #[serde(default)]
    pub platform_online_sales: f64,
    /// THE-437: COD collected by the platform's own rider (bank-settled).
    #[serde(default)]
    pub platform_cod_sales: f64,
    /// Order-level turnover (Σ order totals = `sales.totalSales`). Printed
    /// next to `payment_coverage` so the slip states, in words, which of the
    /// two numbers is which — the founder's 16/09/2026 Z showed €1.636,16 of
    /// orders against €1.105,73 of collected money with nothing naming the
    /// difference. The two are never summed: platform turnover already lives
    /// inside both.
    #[serde(default)]
    pub order_turnover: Option<f64>,
    /// Payment-level turnover (Σ completed payments = `daySummary.total`).
    #[serde(default)]
    pub payment_coverage: Option<f64>,
    pub refunds_total: f64,
    #[serde(default)]
    pub drawer_refunds_total: Option<f64>,
    pub voids_total: f64,
    pub discounts_total: f64,
    pub expenses_total: f64,
    #[serde(default)]
    pub drawer_expenses_total: Option<f64>,
    pub cash_variance: f64,
    #[serde(default)]
    pub tips_total: f64,
    #[serde(default)]
    pub opening_cash: f64,
    #[serde(default)]
    pub closing_cash: f64,
    #[serde(default)]
    pub expected_cash: f64,
    #[serde(default)]
    pub cash_drops: f64,
    #[serde(default)]
    pub driver_cash_given: f64,
    #[serde(default)]
    pub driver_cash_returned: f64,
    #[serde(default)]
    pub staff_payments_total: f64,
    #[serde(default)]
    pub dine_in_orders: i64,
    #[serde(default)]
    pub dine_in_sales: f64,
    #[serde(default)]
    pub takeaway_orders: i64,
    #[serde(default)]
    pub takeaway_sales: f64,
    #[serde(default)]
    pub delivery_orders: i64,
    #[serde(default)]
    pub delivery_sales: f64,
    #[serde(default)]
    pub repair_orders: i64,
    #[serde(default)]
    pub repair_sales: f64,
    #[serde(default)]
    pub expense_lines: Vec<ZReportExpenseEntry>,
    #[serde(default)]
    pub staff_payment_lines: Vec<ZReportStaffPaymentEntry>,
    #[serde(default)]
    pub platform_lines: Vec<ZReportPlatformEntry>,
    #[serde(default)]
    pub staff_reports: Vec<ZReportStaffEntry>,
    /// The unit's phone shifts that closed inside the window, printed after
    /// the local staff. Empty on a Z stored before 1.4.131.
    #[serde(default)]
    pub phone_shifts: Vec<ZReportPhoneShiftEntry>,
    /// Tips that went to a stylist of the order, per staff member. Empty on
    /// a Z stored before 21/10/2026 and on a day without one.
    #[serde(default)]
    pub staff_tips: Vec<ZReportStaffTipEntry>,
    #[serde(default)]
    pub repair_checked_count: u64,
    #[serde(default)]
    pub late_orders: serde_json::Value,
    #[serde(default)]
    pub gift_liability_cash_cents: i64,
    #[serde(default)]
    pub gift_ordinary_adjustment_cents: i64,
    #[serde(default)]
    pub gift_close_lines: Vec<GiftCloseDrawerLine>,
    /// A Z closed on this till without a connection that the server has not
    /// confirmed yet (offline week, founder 21/10/2026): the slip says so
    /// under its title.
    #[serde(default)]
    pub pending_upload: bool,
    /// The records of the window a manager set aside (Ω4), printed as "Not on
    /// the server". Empty on every other Z.
    #[serde(default)]
    pub not_on_server: Vec<ZReportNotOnServerEntry>,
}

/// One record a manager set aside, as the Z prints it (`notOnServer`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ZReportNotOnServerEntry {
    /// The queue table (`payments`, `payment_adjustments`, `staff_shifts`, ...).
    pub table: String,
    #[serde(default)]
    pub amount: Option<f64>,
}

/// The printed name of a set-aside record's kind.
fn z_report_not_on_server_label(table: &str) -> &'static str {
    match table {
        "payments" | "order_payments" => "Payment",
        "payment_adjustments" => "Refund",
        "driver_earnings" | "driver_earning" => "Driver earning",
        "shift_expenses" => "Expense",
        "staff_payments" => "Staff Payment",
        "staff_order_cash_returns" => "Cash return",
        "staff_shifts" | "cash_drawer_sessions" => "Shift",
        _ => "Record",
    }
}

/// The "Not on the server" rows of a Z: `(label key, amount)`.
fn z_report_not_on_server_rows(doc: &ZReportDoc) -> Vec<(&'static str, Option<f64>)> {
    doc.not_on_server
        .iter()
        .map(|entry| (z_report_not_on_server_label(&entry.table), entry.amount))
        .collect()
}

/// The pending-upload header of a Z closed on this till (6 languages).
const Z_PENDING_UPLOAD_LABEL: &str = "Pending upload: closed on this till without a connection";
/// The section title of the set-aside records.
const Z_NOT_ON_SERVER_LABEL: &str = "NOT ON THE SERVER";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "doc", rename_all = "snake_case")]
pub enum ReceiptDocument {
    OrderReceipt(OrderReceiptDoc),
    KitchenTicket(KitchenTicketDoc),
    RepairIntake(RepairIntakeDoc),
    RepairLabel(RepairLabelDoc),
    SaleInvoice(SaleInvoiceDoc),
    ShiftCheckout(ShiftCheckoutDoc),
    ZReport(ZReportDoc),
    DeliverySlip(OrderReceiptDoc),
}

#[derive(Debug, Clone)]
pub struct LayoutConfig {
    pub paper_width: PaperWidth,
    pub template: ReceiptTemplate,
    pub command_profile: CommandProfile,
    pub organization_name: String,
    pub store_address: Option<String>,
    pub store_phone: Option<String>,
    pub vat_number: Option<String>,
    pub vat_country: Option<String>,
    pub tax_office: Option<String>,
    pub footer_text: Option<String>,
    pub show_qr_code: bool,
    pub qr_data: Option<String>,
    pub show_logo: bool,
    pub logo_url: Option<String>,
    pub logo_version: Option<String>,
    pub copy_label: Option<String>,
    pub character_set: String,
    pub greek_render_mode: Option<String>,
    pub escpos_code_page: Option<u8>,
    pub detected_brand: crate::printers::PrinterBrand,
    pub language: String,
    pub store_subtitle: Option<String>,
    pub currency_symbol: String,
    pub font_type: FontType,
    pub layout_density: LayoutDensity,
    pub header_emphasis: HeaderEmphasis,
    pub layout_density_scale: f32,
    /// Use comma as decimal separator (e.g. Greek: 17,70 instead of 17.70).
    pub decimal_comma: bool,
    pub classic_customer_render_mode: ClassicCustomerRenderMode,
    pub emulation_mode: ReceiptEmulationMode,
    pub printable_width_dots: u16,
    pub left_margin_dots: u16,
    pub raster_threshold: u8,
    /// User-configurable text scale for classic receipt layout (0.8–2.0, default 1.25).
    pub text_scale: f32,
    /// User-configurable logo scale (0.5–2.0, default 1.0).
    pub logo_scale: f32,
    /// CSS font-weight for body text (400–800). Controlled by local_settings receipt/body_boldness.
    pub body_font_weight: u32,
    /// The store's IANA zone for printed times (`store_time`); `None` prints
    /// in the device's zone.
    pub store_time_zone: Option<chrono_tz::Tz>,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            paper_width: PaperWidth::Mm80,
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::FullStyle,
            organization_name: "The Small".to_string(),
            store_address: None,
            store_phone: None,
            vat_number: None,
            vat_country: None,
            tax_office: None,
            footer_text: Some("Thank you".to_string()),
            show_qr_code: false,
            qr_data: None,
            show_logo: false,
            logo_url: None,
            logo_version: None,
            copy_label: None,
            character_set: "PC437_USA".to_string(),
            greek_render_mode: None,
            escpos_code_page: None,
            detected_brand: crate::printers::PrinterBrand::Unknown,
            language: "en".to_string(),
            store_subtitle: None,
            currency_symbol: String::new(),
            font_type: FontType::A,
            layout_density: LayoutDensity::Compact,
            header_emphasis: HeaderEmphasis::Strong,
            layout_density_scale: 1.0,
            decimal_comma: false,
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            emulation_mode: ReceiptEmulationMode::Auto,
            printable_width_dots: 576,
            left_margin_dots: 0,
            raster_threshold: 160,
            text_scale: 1.25,
            logo_scale: 1.0,
            body_font_weight: 400,
            store_time_zone: None,
        }
    }
}

fn receipt_vat_number(cfg: &LayoutConfig, number: &str) -> String {
    let lang = cfg.language.as_str();
    if cfg.vat_country.as_deref() == Some("CH") {
        let label = match lang.split(['-', '_']).next().unwrap_or(lang) {
            "de" => "MWST-Nr.",
            "fr" => "N° TVA",
            "it" => "IVA",
            "el" => "ΑΦΜ",
            "sq" => "Nr. i TVSH-së",
            _ => "VAT No.",
        };
        return format!("{label} {number}");
    }
    format!("{}: {number}", receipt_label(lang, "VAT"))
}

/// Translate a receipt label to the given language.
/// Returns the translated string for known keys, or the original key unchanged.
pub fn receipt_label<'a>(lang: &str, key: &'a str) -> &'a str {
    if key == "repairs.money.handCheck.reportLine" {
        return match lang {
            "el" => "Πληρωμές επισκευών που ελέγχθηκαν από υπάλληλο",
            "de" => "Von Hand geprüfte Reparaturzahlungen",
            "fr" => "Paiements de réparation vérifiés à la main",
            "it" => "Pagamenti di riparazione controllati a mano",
            "sq" => "Pagesa riparimesh të kontrolluara me dorë",
            _ => "Repair payments checked by hand",
        };
    }
    if key == "modals.zReport.lateOrders" {
        return match lang {
            "el" => "Παραγγελίες που έφτασαν μετά το κλείσιμο της ημέρας: {{number}}",
            "de" => "Nach Tagesabschluss eingegangene Bestellungen: {{number}}",
            "fr" => "Commandes reçues après la clôture de la journée : {{number}}",
            "it" => "Ordini arrivati dopo la chiusura della giornata: {{number}}",
            "sq" => "Porosi që erdhën pas mbylljes së ditës: {{number}}",
            _ => "Orders that arrived after the day was closed: {{number}}",
        };
    }
    match (lang, key) {
        ("el", "Driver tip") => return "Φιλοδώρημα διανομέα",
        ("de", "Driver tip") => return "Trinkgeld Fahrer",
        ("fr", "Driver tip") => return "Pourboire livreur",
        ("it", "Driver tip") => return "Mancia fattorino",
        ("sq", "Driver tip") => return "Bakshish për korrierin",
        ("el", "Comments:") => return "Σχόλια:",
        ("de", "Comments:") => return "Kommentare:",
        ("fr", "Comments:") => return "Commentaires :",
        ("it", "Comments:") => return "Commenti:",
        ("sq", "Comments:") => return "Komente:",
        _ => {}
    }
    match (lang, key) {
        ("el", "Tips kept") => return "Φιλοδωρήματα που κρατά",
        ("el", "Drawer payout") => return "Πληρωμή από το συρτάρι",
        ("de", "Tips kept") => return "Einbehaltenes Trinkgeld",
        ("de", "Drawer payout") => return "Auszahlung aus der Kasse",
        ("fr", "Tips kept") => return "Pourboires gardés",
        ("fr", "Drawer payout") => return "Paiement depuis la caisse",
        ("it", "Tips kept") => return "Mance trattenute",
        ("it", "Drawer payout") => return "Pagamento dalla cassa",
        ("sq", "Tips kept") => return "Bakshishet që mban",
        ("sq", "Drawer payout") => return "Pagesë nga arka",
        ("el", "Tips kept by the driver") => return "Φιλοδωρήματα που κράτησε ο διανομέας",
        ("de", "Tips kept by the driver") => return "Vom Fahrer einbehaltenes Trinkgeld",
        ("fr", "Tips kept by the driver") => return "Pourboires gardés par le livreur",
        ("it", "Tips kept by the driver") => return "Mance trattenute dal fattorino",
        ("sq", "Tips kept by the driver") => return "Bakshishet që mbajti korrieri",
        ("el", "Online") => return "Ηλεκτρονικά",
        ("fr", "Online") => return "En ligne",
        ("de", "Online") => return "Online bezahlt",
        ("it", "Online") => return "Pagato online",
        ("sq", "Online") => return "Pagesë online",
        ("en", "Phone order source") => return "Phone",
        ("el", "Phone order source") => return "Τηλέφωνο",
        ("de", "Phone order source") => return "Telefon",
        ("fr", "Phone order source") => return "Téléphone",
        ("it", "Phone order source") => return "Telefono",
        ("sq", "Phone order source") => return "Telefon",
        _ => {}
    }
    let collections_label = match (lang, key) {
        ("el", "Net collections") => Some("Καθαρές εισπράξεις"),
        ("el", "of which tips") => Some("εκ των οποίων φιλοδωρήματα"),
        ("de", "Net collections") => Some("Nettoeinnahmen"),
        ("de", "of which tips") => Some("davon Trinkgeld"),
        ("fr", "Net collections") => Some("Encaissements nets"),
        ("fr", "of which tips") => Some("dont pourboires"),
        ("it", "Net collections") => Some("Incassi netti"),
        ("it", "of which tips") => Some("di cui mance"),
        ("sq", "Net collections") => Some("Arkëtime neto"),
        ("sq", "of which tips") => Some("nga të cilat bakshishe"),
        _ => None,
    };
    if let Some(label) = collections_label {
        return label;
    }
    let reconciliation_label = match (lang, key) {
        ("el", "Received") => Some("Εισπράχθηκαν"),
        ("el", "Refunded") => Some("Επιστράφηκαν"),
        ("el", "Kept") => Some("Έμειναν"),
        ("de", "Received") => Some("Eingenommen"),
        ("de", "Refunded") => Some("Erstattet"),
        ("de", "Kept") => Some("Verblieben"),
        ("fr", "Received") => Some("Encaissé"),
        ("fr", "Refunded") => Some("Remboursé"),
        ("fr", "Kept") => Some("Conservé"),
        ("it", "Received") => Some("Incassato"),
        ("it", "Refunded") => Some("Rimborsato"),
        ("it", "Kept") => Some("Rimasto"),
        ("sq", "Received") => Some("Arkëtuar"),
        ("sq", "Refunded") => Some("Rimbursuar"),
        ("sq", "Kept") => Some("Mbetur"),
        _ => None,
    };
    if let Some(label) = reconciliation_label {
        return label;
    }
    let hotel_label = match (lang, key) {
        ("en", "Services") => Some("Services"),
        ("en", "Room service") => Some("Room service"),
        ("en", "Drive-through") => Some("Drive-through"),
        ("en", "Charged to room") => Some("Charged to room"),
        ("en", "Room charges collected") => Some("Room charges collected"),
        ("en", "VAT section") => Some("VAT"),
        ("en", "Take-away marker") => Some("Take-away"),
        ("en", "Delivery marker") => Some("Delivery"),
        ("en", "Delivery platform") => Some("Delivery platform"),
        ("en", "Rate not recorded") => Some("Rate not recorded"),
        ("en", "Tips outside VAT") => Some("Tips outside VAT"),
        ("el", "VAT section") => Some("ΦΠΑ"),
        ("el", "Take-away marker") => Some("Παραλαβή"),
        ("el", "Delivery marker") => Some("Διανομή"),
        ("el", "Delivery platform") => Some("Πλατφόρμα διανομής"),
        ("el", "Rate not recorded") => Some("Μη καταγεγραμμένος συντελεστής"),
        ("el", "Tips outside VAT") => Some("Φιλοδωρήματα εκτός ΦΠΑ"),
        ("de", "VAT section") => Some("MwSt"),
        ("de", "Take-away marker") => Some("Zum Mitnehmen"),
        ("de", "Delivery marker") => Some("Lieferung"),
        ("de", "Delivery platform") => Some("Lieferplattform"),
        ("de", "Rate not recorded") => Some("Steuersatz nicht erfasst"),
        ("de", "Tips outside VAT") => Some("Trinkgeld außerhalb MwSt"),
        ("fr", "VAT section") => Some("TVA"),
        ("fr", "Take-away marker") => Some("À emporter"),
        ("fr", "Delivery marker") => Some("Livraison"),
        ("fr", "Delivery platform") => Some("Plateforme de livraison"),
        ("fr", "Rate not recorded") => Some("Taux non enregistré"),
        ("fr", "Tips outside VAT") => Some("Pourboires hors TVA"),
        ("it", "VAT section") => Some("IVA"),
        ("it", "Take-away marker") => Some("Da asporto"),
        ("it", "Delivery marker") => Some("Consegna"),
        ("it", "Delivery platform") => Some("Piattaforma di consegna"),
        ("it", "Rate not recorded") => Some("Aliquota non registrata"),
        ("it", "Tips outside VAT") => Some("Mance fuori IVA"),
        ("sq", "VAT section") => Some("TVSH"),
        ("sq", "Take-away marker") => Some("Për ta marrë me vete"),
        ("sq", "Delivery marker") => Some("Dërgesë"),
        ("sq", "Delivery platform") => Some("Platformë dërgesash"),
        ("sq", "Rate not recorded") => Some("Norma nuk është regjistruar"),
        ("sq", "Tips outside VAT") => Some("Bakshishe jashtë TVSH"),
        ("en", "Accommodation tax") => Some("Accommodation tax"),
        ("el", "Services") => Some("Υπηρεσίες"),
        ("el", "Room service") => Some("Υπηρεσία δωματίου"),
        ("el", "Drive-through") => Some("Εξυπηρέτηση αυτοκινήτου"),
        ("el", "Charged to room") => Some("Χρέωση στο δωμάτιο"),
        ("el", "Room charges collected") => Some("Εισπράξεις χρεώσεων δωματίου"),
        ("el", "Accommodation tax") => Some("Τέλος διαμονής"),
        ("de", "Services") => Some("Dienstleistungen"),
        ("de", "Room service") => Some("Zimmerservice"),
        ("de", "Drive-through") => Some("Drive-through"),
        ("de", "Charged to room") => Some("Auf das Zimmer gebucht"),
        ("de", "Room charges collected") => Some("Eingezogene Zimmerbuchungen"),
        ("de", "Accommodation tax") => Some("Beherbergungsabgabe"),
        ("fr", "Services") => Some("Prestations"),
        ("fr", "Room service") => Some("Service en chambre"),
        ("fr", "Drive-through") => Some("Service au volant"),
        ("fr", "Charged to room") => Some("Porté sur la chambre"),
        ("fr", "Room charges collected") => Some("Encaissements des charges de chambre"),
        ("fr", "Accommodation tax") => Some("Taxe de séjour"),
        ("it", "Services") => Some("Servizi"),
        ("it", "Room service") => Some("Servizio in camera"),
        ("it", "Drive-through") => Some("Servizio in auto"),
        ("it", "Charged to room") => Some("Addebitato alla camera"),
        ("it", "Room charges collected") => Some("Addebiti camera incassati"),
        ("it", "Accommodation tax") => Some("Imposta di soggiorno"),
        ("sq", "Services") => Some("Shërbime"),
        ("sq", "Room service") => Some("Shërbim në dhomë"),
        ("sq", "Drive-through") => Some("Shërbim në makinë"),
        ("sq", "Charged to room") => Some("Ngarkuar në dhomë"),
        ("sq", "Room charges collected") => Some("Pagesa të mbledhura për dhomën"),
        ("sq", "Accommodation tax") => Some("Taksa e qëndrimit"),
        _ => None,
    };
    if let Some(label) = hotel_label {
        return label;
    }
    match lang {
        "el" => match key {
            "Order" => "\u{03A0}\u{03B1}\u{03C1}\u{03B1}\u{03B3}\u{03B3}\u{03B5}\u{03BB}\u{03AF}\u{03B1}",
            "Type" => "\u{03A4}\u{03CD}\u{03C0}\u{03BF}\u{03C2}",
            "Date" => "\u{0397}\u{03BC}/\u{03BD}\u{03AF}\u{03B1}",
            "Table" => "\u{03A4}\u{03C1}\u{03B1}\u{03C0}\u{03AD}\u{03B6}\u{03B9}",
            "Customer" => "\u{03A0}\u{03B5}\u{03BB}\u{03AC}\u{03C4}\u{03B7}\u{03C2}",
            "DELIVERY" => "\u{03A0}\u{0391}\u{03A1}\u{0391}\u{0394}\u{039F}\u{03A3}\u{0397}",
            "DELIVERY SLIP" => "\u{0394}\u{0395}\u{039B}\u{03A4}\u{0399}\u{039F} \u{0394}\u{0399}\u{0391}\u{039D}\u{039F}\u{039C}\u{0397}\u{03A3}",
            "Driver" => "\u{039F}\u{03B4}\u{03B7}\u{03B3}\u{03CC}\u{03C2}",
            "Driver ID" => "ID \u{039F}\u{03B4}\u{03B7}\u{03B3}\u{03BF}\u{03CD}",
            "Address" => "\u{0394}\u{03B9}\u{03B5}\u{03CD}\u{03B8}\u{03C5}\u{03BD}\u{03C3}\u{03B7}",
            "City" => "\u{03A0}\u{03CC}\u{03BB}\u{03B7}",
            "Postal Code" => "\u{03A4}.\u{039A}.",
            "Floor" => "\u{038C}\u{03C1}\u{03BF}\u{03C6}\u{03BF}\u{03C2}",
            "Name on ringer" => "\u{039A}\u{03BF}\u{03C5}\u{03B4}\u{03BF}\u{03CD}\u{03BD}\u{03B9}",
            "ITEMS" => "\u{0395}\u{0399}\u{0394}\u{0397}",
            "TOTALS" => "\u{03A3}\u{03A5}\u{039D}\u{039F}\u{039B}\u{0391}",
            "Subtotal" => "\u{03A5}\u{03C0}\u{03BF}\u{03C3}\u{03CD}\u{03BD}\u{03BF}\u{03BB}\u{03BF}",
            "Discount" => "\u{0388}\u{03BA}\u{03C0}\u{03C4}\u{03C9}\u{03C3}\u{03B7}",
            "Tax" => "\u{03A6}\u{03A0}\u{0391}",
            "Of which VAT" => "Εκ των οποίων ΦΠΑ",
            "Delivery" => "\u{039C}\u{03B5}\u{03C4}\u{03B1}\u{03C6}\u{03BF}\u{03C1}\u{03B9}\u{03BA}\u{03AC}",
            "Repairs" => "\u{0395}\u{03C0}\u{03B9}\u{03C3}\u{03BA}\u{03B5}\u{03C5}\u{03AD}\u{03C2}",
            "Tip" => "\u{03A6}\u{03B9}\u{03BB}\u{03BF}\u{03B4}\u{03CE}\u{03C1}\u{03B7}\u{03BC}\u{03B1}",
            "TOTAL" => "\u{03A3}\u{03A5}\u{039D}\u{039F}\u{039B}\u{039F}",
            "PAYMENT" => "\u{03A0}\u{039B}\u{0397}\u{03A1}\u{03A9}\u{039C}\u{0397}",
            "METHOD" => "\u{03A4}\u{03C1}\u{03CC}\u{03C0}\u{03BF}\u{03C2}",
            "Cash" => "\u{039C}\u{03B5}\u{03C4}\u{03C1}\u{03B7}\u{03C4}\u{03AC}",
            "Card" => "\u{039A}\u{03AC}\u{03C1}\u{03C4}\u{03B1}",
            "Received" => "\u{0395}\u{03B9}\u{03C3}\u{03C0}\u{03C1}\u{03AC}\u{03C7}\u{03B8}\u{03B7}\u{03BA}\u{03B5}",
            "Change" => "\u{03A1}\u{03AD}\u{03C3}\u{03C4}\u{03B1}",
            "Other" => "\u{0386}\u{03BB}\u{03BB}\u{03BF}",
            "Gift Card" => "Δωροκάρτα",
            "ADJUSTMENTS" => "\u{03A0}\u{03A1}\u{039F}\u{03A3}\u{0391}\u{03A1}\u{039C}\u{039F}\u{0393}\u{0395}\u{03A3}",
            "Void" => "\u{0391}\u{03BA}\u{03CD}\u{03C1}\u{03C9}\u{03C3}\u{03B7}",
            "Refund" => "\u{0395}\u{03C0}\u{03B9}\u{03C3}\u{03C4}\u{03C1}\u{03BF}\u{03C6}\u{03AE}",
            "VOID" => "\u{0391}\u{039A}\u{03A5}\u{03A1}\u{03A9}\u{03A3}\u{0397}",
            "REFUND" => "\u{0395}\u{03A0}\u{0399}\u{03A3}\u{03A4}\u{03A1}\u{039F}\u{03A6}\u{0397}",
            "Thank you" => "\u{0395}\u{03C5}\u{03C7}\u{03B1}\u{03C1}\u{03B9}\u{03C3}\u{03C4}\u{03BF}\u{03CD}\u{03BC}\u{03B5}",
            "Thank you visit" => "\u{0395}\u{03C5}\u{03C7}\u{03B1}\u{03C1}\u{03B9}\u{03C3}\u{03C4}\u{03BF}\u{03CD}\u{03BC}\u{03B5} \u{03B3}\u{03B9}\u{03B1} \u{03C4}\u{03B7}\u{03BD} \u{03B5}\u{03C0}\u{03AF}\u{03C3}\u{03BA}\u{03B5}\u{03C8}\u{03AE} \u{03C3}\u{03B1}\u{03C2}!",
            "Thank you preference" => "\u{0395}\u{03C5}\u{03C7}\u{03B1}\u{03C1}\u{03B9}\u{03C3}\u{03C4}\u{03BF}\u{03CD}\u{03BC}\u{03B5} \u{03B3}\u{03B9}\u{03B1} \u{03C4}\u{03B7}\u{03BD} \u{03C0}\u{03C1}\u{03BF}\u{03C4}\u{03AF}\u{03BC}\u{03B7}\u{03C3}\u{03B7}!",
            "Payment method" => "\u{03A4}\u{03C1}\u{03CC}\u{03C0}\u{03BF}\u{03C2} \u{03C0}\u{03BB}\u{03B7}\u{03C1}\u{03C9}\u{03BC}\u{03AE}\u{03C2}",
            "VAT" => "\u{0391}\u{03A6}\u{039C}",
            "TAX_OFFICE" => "\u{0394}\u{039F}\u{03A5}",
            "Shift" => "\u{0392}\u{03AC}\u{03C1}\u{03B4}\u{03B9}\u{03B1}",
            "Staff" => "\u{03A0}\u{03C1}\u{03BF}\u{03C3}\u{03C9}\u{03C0}\u{03B9}\u{03BA}\u{03CC}",
            "SHIFT CHECKOUT" => "ΚΛΕΙΣΙΜΟ ΒΑΡΔΙΑΣ",
            "Z REPORT" => "ΑΝΑΦΟΡΑ Z",
            "Role" => "Ρόλος",
            "Cashier" => "Ταμίας",
            "Manager" => "Διευθυντής",
            "Kitchen" => "Κουζίνα",
            "Server" => "Σερβιτόρος",
            "Shifts" => "Βάρδιες",
            "Terminal" => "Τερματικό",
            "Check-in" => "Έναρξη",
            "Check-out" => "Λήξη",
            "Orders" => "Παραγγελίες",
            "Sales" => "Πωλήσεις",
            "Expenses" => "Έξοδα",
            "Expense" => "Έξοδο",
            "Refunds" => "Επιστροφές",
            "Opening" => "Άνοιγμα",
            "Expected" => "Αναμενόμενο",
            "Closing" => "Κλείσιμο",
            "Variance" => "Διαφορά",
            "DRIVER DELIVERIES" => "ΠΑΡΑΔΟΣΕΙΣ ΟΔΗΓΟΥ",
            "Generated" => "Δημιουργία",
            "Gross" => "Μικτά",
            "Net" => "Καθαρά",
            "Voids" => "Ακυρώσεις",
            "Discounts" => "Εκπτώσεις",
            "DELIVERIES" => "ΠΑΡΑΔΟΣΕΙΣ",
            "DRIVER SUMMARY" => "ΣΥΝΟΨΗ ΟΔΗΓΟΥ",
            "Card Online" => "Κάρτα online",
            "Delivery Fees" => "Χρεώσεις Παράδοσης",
            "Starting" => "Εκκίνηση",
            "Starting Amount" => "Αρχικό Ποσό",
            "+ Cash" => "+ Μετρητά",
            "- Expenses" => "- Έξοδα",
            "= To Return" => "= Προς Επιστροφή",
            "Amount to be Returned" | "Return" => "Επιστροφή",
            "Actual Returned" => "Πραγματική Επιστροφή",
            "Canceled/Refunded" => "Ακυρωμένα/Επιστροφές",
            "SALES" => "ΠΩΛΗΣΕΙΣ",
            "PAYMENTS" => "ΠΛΗΡΩΜΕΣ",
            "Tips" | "Tips Received" => "Φιλοδωρήματα",
            "ORDER BREAKDOWN" => "ΑΝΑΛΥΣΗ ΠΑΡΑΓΓΕΛΙΩΝ",
            "EXPENSE ANALYSIS" => "ΑΝΑΛΥΣΗ ΕΞΟΔΩΝ",
            "EXPENSES" => "ΕΞΟΔΑ",
            "PLATFORMS" => "ΠΛΑΤΦΟΡΜΕΣ",
            "Platforms Total" => "Σύνολο Πλατφορμών",
            "Collected" => "Εισπράχθηκαν",
            "Total Expenses" => "Σύνολο Εξόδων",
            "Dine-in" => "Επιτόπου",
            "Takeaway" => "Παραλαβή",
            "CASH DRAWER" => "ΤΑΜΕΙΟ",
            "STAFF" => "ΠΡΟΣΩΠΙΚΟ",
            "Cash Sales" => "Πωλήσεις Μετρητών",
            "Platform Online" => "Πλατφόρμα Online",
            "Platform COD" => "Αντικαταβ. Πλατφόρμας",
            "Rider tip" => "ΤΙΡ ΓΙΑ ΔΙΑΝΟΜΕΑ",
            "Order Code" => "ΚΩΔΙΚΟΣ ΠΑΡΑΓΓΕΛΙΑΣ",
            "Platform rider" => "ΔΙΑΝΟΜΕΑΣ ΠΛΑΤΦΟΡΜΑΣ",
            "Store driver" => "ΔΙΚΟΣ ΣΑΣ ΔΙΑΝΟΜΕΑΣ",
            "Cash on delivery" => "ΑΝΤΙΚΑΤΑΒΟΛΗ",
            "Cash payment" => "Πληρωμή με μετρητά",
            "Paid" => "Πληρωμένη",
            "Paid online" => "Πληρωμένη online",
            "Partial subtotal" => "Μερικό σύνολο",
            "Thank you for your order" => "Ευχαριστούμε για την προτίμηση",
            "Till Cash Sales" => "Μετρητά Ταμείου",
            "Net Driver Cash" => "Καθαρά από Οδηγούς",
            "All Cash Out" => "Σύνολο Εκροών",
            "Money In Drawer" => "Χρήματα στο Ταμείο",
            "Drawer" => "Ταμείο",
            "Card Sales" => "Πωλήσεις Κάρτας",
            "Cash Drops" => "Αποσύρσεις Μετρητών",
            "Driver Given" => "Δόθηκαν σε Οδηγό",
            "Driver Returned" => "Επιστράφηκαν από Οδηγό",
            "Transferred Staff" => "Μεταφερμένο Προσωπικό",
            "Transferred Staff Returns" => "Επιστροφές Μεταφερμένου Προσωπικού",
            "Expected In Drawer" => "Αναμενόμενο στο Ταμείο",
            "Counted Cash" => "Μετρημένα Μετρητά",
            "Staff Payment" => "Πληρωμή Προσωπικού",
            "Staff Payments" => "Πληρωμές Προσωπικού",
            "STAFF PAYMENT" => "ΠΛΗΡΩΜΗ ΠΡΟΣΩΠΙΚΟΥ",
            "STAFF PAYMENTS" => "ΠΛΗΡΩΜΕΣ ΠΡΟΣΩΠΙΚΟΥ",
            "Staff Payouts" => "Εκταμιεύσεις Προσωπικού",
            "Staff Payouts*" => "Εκταμιεύσεις Προσωπικού*",
            "STAFF PAYOUTS" => "ΕΚΤΑΜΙΕΥΣΕΙΣ ΠΡΟΣΩΠΙΚΟΥ",
            "Payout" => "Εκταμίευση",
            "Staff Payments*" => "Εκταμιεύσεις Προσωπικού*",
            "Informational only" => "Μόνο για ενημέρωση",
            "KITCHEN TICKET" => "\u{0394}\u{0395}\u{039B}\u{03A4}\u{0399}\u{039F} \u{039A}\u{039F}\u{03A5}\u{0396}\u{0399}\u{039D}\u{0391}\u{03A3}",
            "Phone" => "\u{03A4}\u{03B7}\u{03BB}",
            "No items" => "\u{03A7}\u{03C9}\u{03C1}\u{03AF}\u{03C2} \u{03B5}\u{03AF}\u{03B4}\u{03B7}",
            "No payment recorded" => "Δεν καταγράφηκε πληρωμή",
            "Note" => "Σημείωση",
            "Without" => "Χωρίς",
            "Little" => "Λίγο",
            "Category" => "Κατηγορία",
            "Road" => "\u{039F}\u{03B4}\u{03CC}\u{03C2}",
            "Ringer" => "\u{039A}\u{03BF}\u{03C5}\u{03B4}\u{03BF}\u{03CD}\u{03BD}\u{03B9}",
            "Postal" => "\u{03A4}.\u{039A}.",
            // Repair intake slip and label (THE-439). Same words as Android.
            "NOT A FISCAL RECEIPT" => "ΔΕΝ ΑΠΟΤΕΛΕΙ ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ",
            "REPAIR INTAKE" => "ΠΑΡΑΛΑΒΗ ΕΠΙΣΚΕΥΗΣ",
            "Repair" => "Επισκευή",
            "Device" => "Συσκευή",
            "Identifier" => "Αναγνωριστικό",
            "Received on" => "Παραλαβή",
            "Due" => "Προθεσμία",
            "Branch" => "Κατάστημα",
            "Contact" => "Επικοινωνία",
            "Ordinary expected" => "Αναμενόμενο συνήθων κινήσεων",
            "Gift card liability cash" => "Μετρητά υποχρέωσης δωροκαρτών",
            "Currency" => "Νόμισμα",
            "Close confirmed" => "Επιβεβαίωση κλεισίματος",
            "Ordinary adjustment" => "Προσαρμογή συνήθων κινήσεων",
            "Gift card drawer closes (confirmed)" => {
                "Κλεισίματα ταμείου δωροκαρτών (επιβεβαιωμένα)"
            }
            "COMPLETED" => "ΟΛΟΚΛΗΡΩΘΗΚΕ",
            "CANCELED" => "ΑΚΥΡΩΘΗΚΕ",
            "TEST ORDER" => "ΔΟΚΙΜΗ TEST",
            "PHONE SHIFTS" => "ΒΑΡΔΙΕΣ ΚΙΝΗΤΩΝ",
            "TIPS BY STAFF" => "ΦΙΛΟΔΩΡΗΜΑΤΑ ΑΝΑ ΥΠΑΛΛΗΛΟ",
            "Discarded corrections without money" => "Διορθώσεις που απορρίφθηκαν χωρίς χρήματα",
            "Collection" => "Είσπραξη",
            "Mobile" => "Κινητό",
            "Handover" => "Παράδοση",
            "Handed over" => "Παραδόθηκε",
            "To receive" => "Προς παραλαβή",
            "Nothing to hand over" => "Τίποτα για παράδοση",
            "Not counted" => "Χωρίς καταμέτρηση",
            "Pending upload: closed on this till without a connection" => {
                "Αναμένει αποστολή: έκλεισε σε αυτό το ταμείο χωρίς σύνδεση"
            }
            "NOT ON THE SERVER" => "ΔΕΝ ΕΦΤΑΣΑΝ ΣΤΟΝ ΔΙΑΚΟΜΙΣΤΗ",
            "Payment" => "Πληρωμή",
            "Driver earning" => "Αμοιβή οδηγού",
            "Cash return" => "Επιστροφή μετρητών",
            "Record" => "Εγγραφή",
            _ => key,
        },
        "de" => match key {
            "Order" => "Bestellung",
            "Type" => "Typ",
            "Date" => "Datum",
            "Table" => "Tisch",
            "Customer" => "Kunde",
            "DELIVERY" => "LIEFERUNG",
            "DELIVERY SLIP" => "LIEFERSCHEIN",
            "Driver" => "Fahrer",
            "Driver ID" => "Fahrer-ID",
            "Address" => "Adresse",
            "City" => "Stadt",
            "Postal Code" => "PLZ",
            "Floor" => "Etage",
            "Name on ringer" => "Name an Klingel",
            "ITEMS" => "ARTIKEL",
            "TOTALS" => "SUMMEN",
            "Subtotal" => "Zwischensumme",
            "Discount" => "Rabatt",
            "Tax" => "MwSt",
            "Of which VAT" => "Davon MwSt",
            "Delivery" => "Lieferung",
            "Repairs" => "Reparaturen",
            "Tip" => "Trinkgeld",
            "TOTAL" => "GESAMT",
            "PAYMENT" => "ZAHLUNG",
            "METHOD" => "METHODE",
            "Cash" => "Bar",
            "Card" => "Karte",
            "Received" => "Erhalten",
            "Change" => "Wechselgeld",
            "Other" => "Andere",
            "Gift Card" => "Geschenkkarte",
            "ADJUSTMENTS" => "KORREKTUREN",
            "Void" => "Storno",
            "Refund" => "Erstattung",
            "Thank you" => "Vielen Dank",
            "Thank you visit" => "Vielen Dank f\u{00FC}r Ihren Besuch!",
            "Thank you preference" => "Vielen Dank f\u{00FC}r Ihre Wahl!",
            "Payment method" => "Zahlungsmethode",
            "VAT" => "USt-IdNr.",
            "TAX_OFFICE" => "Finanzamt",
            "Shift" => "Schicht",
            "Staff" => "Personal",
            "SHIFT CHECKOUT" => "SCHICHT-ABSCHLUSS",
            "Z REPORT" => "Z-BERICHT",
            "Role" => "Rolle",
            "Cashier" => "Kassierer",
            "Manager" => "Manager",
            "Kitchen" => "Kueche",
            "Server" => "Service",
            "Shifts" => "Schichten",
            "Terminal" => "Terminal",
            "Check-in" => "Check-in",
            "Check-out" => "Check-out",
            "Orders" => "Bestellungen",
            "Sales" => "Umsatz",
            "Expenses" => "Ausgaben",
            "Expense" => "Ausgabe",
            "Refunds" => "Erstattungen",
            "Opening" => "Anfang",
            "Expected" => "Erwartet",
            "Closing" => "Abschluss",
            "Variance" => "Differenz",
            "DRIVER DELIVERIES" => "FAHRER-LIEFERUNGEN",
            "Generated" => "Erstellt",
            "Gross" => "Brutto",
            "Net" => "Netto",
            "Voids" => "Stornos",
            "Discounts" => "Rabatte",
            "DELIVERIES" => "LIEFERUNGEN",
            "DRIVER SUMMARY" => "FAHRER-ZUSAMMENFASSUNG",
            "Card Online" => "Karte online",
            "Delivery Fees" => "Liefergebuhren",
            "Starting" => "Start",
            "Starting Amount" => "Startbetrag",
            "+ Cash" => "+ Bar",
            "- Expenses" => "- Ausgaben",
            "= To Return" => "= Rueckgabe",
            "Amount to be Returned" | "Return" => "Rueckgabe",
            "Actual Returned" => "Tatsaechlich retour",
            "Canceled/Refunded" => "Storniert/Erstattet",
            "SALES" => "UMSATZ",
            "PAYMENTS" => "ZAHLUNGEN",
            "Tips" => "Trinkgelder",
            "Tips Received" => "Erhaltene Trinkgelder",
            "ORDER BREAKDOWN" => "BESTELL-UEBERSICHT",
            "EXPENSE ANALYSIS" => "AUSGABENDETAILS",
            "EXPENSES" => "AUSGABEN",
            "PLATFORMS" => "PLATTFORMEN",
            "Platforms Total" => "Plattformen gesamt",
            "Collected" => "Vereinnahmt",
            "Total Expenses" => "Ausgaben gesamt",
            "Dine-in" => "Vor Ort",
            "Takeaway" => "Mitnahme",
            "CASH DRAWER" => "KASSENSCHADE",
            "STAFF" => "PERSONAL",
            "Cash Sales" => "Barumsatz",
            "Platform Online" => "Plattform Online",
            "Platform COD" => "Plattform-Nachnahme",
            "Rider tip" => "Trinkgeld Fahrer",
            "Order Code" => "Bestellcode",
            "Platform rider" => "Plattform-Fahrer",
            "Store driver" => "Eigener Fahrer",
            "Cash on delivery" => "Nachnahme",
            "Cash payment" => "Barzahlung",
            "Paid" => "Bezahlt",
            "Paid online" => "Online bezahlt",
            "Partial subtotal" => "Zwischensumme",
            "Thank you for your order" => "Danke für Ihr Vertrauen",
            "Till Cash Sales" => "Barumsatz Kasse",
            "Net Driver Cash" => "Fahrer Bargeld netto",
            "All Cash Out" => "Alle Barausgaben",
            "Money In Drawer" => "Bargeld in der Kasse",
            "Drawer" => "Kasse",
            "Card Sales" => "Kartenumsatz",
            "Cash Drops" => "Barentnahmen",
            "Driver Given" => "Fahrer ausgezahlt",
            "Driver Returned" => "Vom Fahrer retour",
            "Transferred Staff" => "Übertragenes Personal",
            "Transferred Staff Returns" => "Übernommene Personalrückgaben",
            "Expected In Drawer" => "Erwartet in der Kasse",
            "Counted Cash" => "Gezähltes Bargeld",
            "Staff Payment" => "Mitarbeiterzahlung",
            "Staff Payments" => "Mitarbeiterzahlungen",
            "STAFF PAYMENT" => "MITARBEITERZAHLUNG",
            "STAFF PAYMENTS" => "MITARBEITERZAHLUNGEN",
            "Staff Payouts" => "Mitarbeiterauszahlungen",
            "Staff Payouts*" => "Mitarbeiterauszahlungen*",
            "STAFF PAYOUTS" => "MITARBEITERAUSZAHLUNGEN",
            "Payout" => "Auszahlung",
            "Staff Payments*" => "Mitarbeiterauszahlungen*",
            "Informational only" => "Nur Information",
            "KITCHEN TICKET" => "K\u{00DC}CHENBON",
            "Phone" => "Tel.",
            "No items" => "Keine Artikel",
            "No payment recorded" => "Keine Zahlung erfasst",
            "Note" => "Notiz",
            "Without" => "Ohne",
            "Little" => "Wenig",
            "Category" => "Kategorie",
            "Road" => "Stra\u{00DF}e",
            "Ringer" => "Klingel",
            "Postal" => "PLZ",
            "NOT A FISCAL RECEIPT" => "KEIN FISKALBELEG",
            "REPAIR INTAKE" => "REPARATURANNAHME",
            "Repair" => "Reparatur",
            "Device" => "Gerät",
            "Identifier" => "Kennung",
            "Received on" => "Angenommen am",
            "Due" => "Fällig am",
            "Branch" => "Filiale",
            "Contact" => "Kontakt",
            "Ordinary expected" => "Regulär erwartet",
            "Gift card liability cash" => "Bargeld Gutscheinverbindlichkeit",
            "Currency" => "Währung",
            "Close confirmed" => "Abschluss bestätigt",
            "Ordinary adjustment" => "Reguläre Anpassung",
            "Gift card drawer closes (confirmed)" => {
                "Kassenabschlüsse mit Gutscheinen (bestätigt)"
            }
            "COMPLETED" => "ABGESCHLOSSEN",
            "CANCELED" => "STORNIERT",
            "TEST ORDER" => "TESTBESTELLUNG",
            "PHONE SHIFTS" => "HANDY-SCHICHTEN",
            "TIPS BY STAFF" => "TRINKGELD PRO MITARBEITER",
            "Discarded corrections without money" => "Ohne Geldbewegung verworfene Korrekturen",
            "Collection" => "Einzug",
            "Mobile" => "Handy",
            "Handover" => "Übergabe",
            "Handed over" => "Übergeben",
            "To receive" => "Noch zu übernehmen",
            "Nothing to hand over" => "Nichts zu übergeben",
            "Not counted" => "Nicht gezählt",
            "Pending upload: closed on this till without a connection" => {
                "Übertragung ausstehend: an dieser Kasse ohne Verbindung abgeschlossen"
            }
            "NOT ON THE SERVER" => "NICHT AUF DEM SERVER",
            "Payment" => "Zahlung",
            "Driver earning" => "Fahrerverdienst",
            "Cash return" => "Bargeldrückgabe",
            "Record" => "Eintrag",
            _ => key,
        },
        "fr" => match key {
            "Order" => "Commande",
            "Type" => "Type",
            "Date" => "Date",
            "Table" => "Table",
            "Customer" => "Client",
            "DELIVERY" => "LIVRAISON",
            "DELIVERY SLIP" => "BON DE LIVRAISON",
            "Driver" => "Livreur",
            "Driver ID" => "ID Livreur",
            "Address" => "Adresse",
            "City" => "Ville",
            "Postal Code" => "Code postal",
            "Floor" => "Etage",
            "Name on ringer" => "Nom sur sonnette",
            "ITEMS" => "ARTICLES",
            "TOTALS" => "TOTAUX",
            "Subtotal" => "Sous-total",
            "Discount" => "Remise",
            "Tax" => "TVA",
            "Of which VAT" => "Dont TVA",
            "Delivery" => "Livraison",
            "Repairs" => "Reparations",
            "Tip" => "Pourboire",
            "TOTAL" => "TOTAL",
            "PAYMENT" => "PAIEMENT",
            "METHOD" => "MODE",
            "Cash" => "Especes",
            "Card" => "Carte",
            "Received" => "Recu",
            "Change" => "Monnaie",
            "Other" => "Autre",
            "Gift Card" => "Carte cadeau",
            "ADJUSTMENTS" => "AJUSTEMENTS",
            "Void" => "Annulation",
            "Refund" => "Remboursement",
            "Thank you" => "Merci",
            "Thank you visit" => "Merci de votre visite!",
            "Thank you preference" => "Merci de votre pr\u{00E9}f\u{00E9}rence!",
            "Payment method" => "Mode de paiement",
            "VAT" => "TVA",
            "TAX_OFFICE" => "Bureau fiscal",
            "Shift" => "Service",
            "Staff" => "Personnel",
            "SHIFT CHECKOUT" => "CL\u{00D4}TURE DE SERVICE",
            "Z REPORT" => "RAPPORT Z",
            "Role" => "R\u{00F4}le",
            "Cashier" => "Caissier",
            "Manager" => "Manager",
            "Kitchen" => "Cuisine",
            "Server" => "Serveur",
            "Shifts" => "Shifts",
            "Terminal" => "Terminal",
            "Check-in" => "Debut",
            "Check-out" => "Fin",
            "Orders" => "Commandes",
            "Sales" => "Ventes",
            "Expenses" => "Depenses",
            "Expense" => "Depense",
            "Refunds" => "Remboursements",
            "Opening" => "Ouverture",
            "Expected" => "Attendu",
            "Closing" => "Cloture",
            "Variance" => "Ecart",
            "DRIVER DELIVERIES" => "LIVRAISONS LIVREUR",
            "Generated" => "Genere",
            "Gross" => "Brut",
            "Net" => "Net",
            "Voids" => "Annulations",
            "Discounts" => "Remises",
            "DELIVERIES" => "LIVRAISONS",
            "DRIVER SUMMARY" => "RESUME LIVREUR",
            "Card Online" => "Carte en ligne",
            "Delivery Fees" => "Frais de livraison",
            "Starting" => "Depart",
            "Starting Amount" => "Montant initial",
            "+ Cash" => "+ Especes",
            "- Expenses" => "- Depenses",
            "= To Return" => "= A rendre",
            "Amount to be Returned" | "Return" => "Retour",
            "Actual Returned" => "Rendu effectif",
            "Canceled/Refunded" => "Annule/Rembourse",
            "SALES" => "VENTES",
            "PAYMENTS" => "PAIEMENTS",
            "Tips" => "Pourboires",
            "Tips Received" => "Pourboires reçus",
            "ORDER BREAKDOWN" => "REPARTITION COMMANDES",
            "EXPENSE ANALYSIS" => "DETAIL DES DEPENSES",
            "EXPENSES" => "DEPENSES",
            "PLATFORMS" => "PLATEFORMES",
            "Platforms Total" => "Total plateformes",
            "Collected" => "Encaissé",
            "Total Expenses" => "Total des depenses",
            "Dine-in" => "Sur place",
            "Takeaway" => "A emporter",
            "CASH DRAWER" => "CAISSE",
            "STAFF" => "PERSONNEL",
            "Cash Sales" => "Ventes especes",
            "Platform Online" => "Plateforme en ligne",
            "Platform COD" => "C/R plateforme",
            "Rider tip" => "Pourboire livreur",
            "Order Code" => "Code commande",
            "Platform rider" => "Livreur plateforme",
            "Store driver" => "Votre livreur",
            "Cash on delivery" => "Contre-remboursement",
            "Cash payment" => "Paiement en especes",
            "Paid" => "Payee",
            "Paid online" => "Payee en ligne",
            "Partial subtotal" => "Sous-total partiel",
            "Thank you for your order" => "Merci de votre confiance",
            "Till Cash Sales" => "Ventes especes caisse",
            "Net Driver Cash" => "Especes livreurs nettes",
            "All Cash Out" => "Toutes sorties especes",
            "Money In Drawer" => "Argent en caisse",
            "Drawer" => "Caisse",
            "Card Sales" => "Ventes carte",
            "Cash Drops" => "Sorties especes",
            "Driver Given" => "Donne au livreur",
            "Driver Returned" => "Rendu par livreur",
            "Transferred Staff" => "Personnel transfere",
            "Transferred Staff Returns" => "Retours du personnel transfere",
            "Expected In Drawer" => "Attendu en caisse",
            "Counted Cash" => "Especes comptees",
            "Staff Payment" => "Paiement du personnel",
            "Staff Payments" => "Paiements du personnel",
            "STAFF PAYMENT" => "PAIEMENT DU PERSONNEL",
            "STAFF PAYMENTS" => "PAIEMENTS DU PERSONNEL",
            "Staff Payouts" => "Decaissements du personnel",
            "Staff Payouts*" => "Decaissements du personnel*",
            "STAFF PAYOUTS" => "DECAISSEMENTS DU PERSONNEL",
            "Payout" => "Decaissement",
            "Staff Payments*" => "Decaissements du personnel*",
            "Informational only" => "Information seulement",
            "KITCHEN TICKET" => "BON CUISINE",
            "Phone" => "T\u{00E9}l.",
            "Road" => "Rue",
            "Ringer" => "Sonnette",
            "Postal" => "CP",
            "No items" => "Aucun article",
            "No payment recorded" => "Aucun paiement enregistre",
            "Note" => "Note",
            "Without" => "Sans",
            "Little" => "Peu",
            "Category" => "Categorie",
            "NOT A FISCAL RECEIPT" => "DOCUMENT NON FISCAL",
            "REPAIR INTAKE" => "PRISE EN CHARGE RÉPARATION",
            "Repair" => "Réparation",
            "Device" => "Appareil",
            "Identifier" => "Identifiant",
            "Received on" => "Reçu le",
            "Due" => "Échéance",
            "Branch" => "Établissement",
            // Same word in French and English.
            "Contact" => "Contact",
            "Ordinary expected" => "Attendu ordinaire",
            "Gift card liability cash" => "Espèces passif cartes cadeaux",
            "Currency" => "Devise",
            "Close confirmed" => "Clôture confirmée",
            "Ordinary adjustment" => "Ajustement ordinaire",
            "Gift card drawer closes (confirmed)" => {
                "Clôtures de caisse cartes cadeaux (confirmées)"
            }
            "COMPLETED" => "TERMINÉE",
            "CANCELED" => "ANNULÉE",
            "TEST ORDER" => "COMMANDE TEST",
            "PHONE SHIFTS" => "SERVICES TELEPHONE",
            "TIPS BY STAFF" => "POURBOIRES PAR EMPLOYÉ",
            "Discarded corrections without money" => "Corrections abandonnées sans mouvement d’argent",
            "Collection" => "Encaissement",
            "Mobile" => "Telephone",
            "Handover" => "Remise",
            "Handed over" => "Remis",
            "To receive" => "A recevoir",
            "Nothing to hand over" => "Rien a remettre",
            "Not counted" => "Non compte",
            "Pending upload: closed on this till without a connection" => {
                "Envoi en attente : clôturé sur cette caisse sans connexion"
            }
            "NOT ON THE SERVER" => "PAS SUR LE SERVEUR",
            "Payment" => "Paiement",
            "Driver earning" => "Gain du livreur",
            "Cash return" => "Retour d'espèces",
            "Record" => "Enregistrement",
            _ => key,
        },
        "it" => match key {
            "Order" => "Ordine",
            "Type" => "Tipo",
            "Date" => "Data",
            "Table" => "Tavolo",
            "Customer" => "Cliente",
            "DELIVERY" => "CONSEGNA",
            "DELIVERY SLIP" => "BOLLA CONSEGNA",
            "Driver" => "Corriere",
            "Driver ID" => "ID Corriere",
            "Address" => "Indirizzo",
            "City" => "Citta",
            "Postal Code" => "CAP",
            "Floor" => "Piano",
            "Name on ringer" => "Nome citofono",
            "ITEMS" => "ARTICOLI",
            "TOTALS" => "TOTALI",
            "Subtotal" => "Subtotale",
            "Discount" => "Sconto",
            "Tax" => "IVA",
            "Of which VAT" => "Di cui IVA",
            "Delivery" => "Consegna",
            "Repairs" => "Riparazioni",
            "Tip" => "Mancia",
            "TOTAL" => "TOTALE",
            "PAYMENT" => "PAGAMENTO",
            "METHOD" => "METODO",
            "Cash" => "Contanti",
            "Card" => "Carta",
            "Received" => "Ricevuto",
            "Change" => "Resto",
            "Other" => "Altro",
            "Gift Card" => "Carta regalo",
            "ADJUSTMENTS" => "RETTIFICHE",
            "Void" => "Annullamento",
            "Refund" => "Rimborso",
            "Thank you" => "Grazie",
            "Thank you visit" => "Grazie per la vostra visita!",
            "Thank you preference" => "Grazie per la vostra preferenza!",
            "Payment method" => "Metodo di pagamento",
            "VAT" => "P.IVA",
            "TAX_OFFICE" => "Ufficio fiscale",
            "Shift" => "Turno",
            "Staff" => "Personale",
            "SHIFT CHECKOUT" => "CHIUSURA TURNO",
            "Z REPORT" => "RAPPORTO Z",
            "Role" => "Ruolo",
            "Cashier" => "Cassiere",
            "Manager" => "Manager",
            "Kitchen" => "Cucina",
            "Server" => "Cameriere",
            "Shifts" => "Turni",
            "Terminal" => "Terminale",
            "Check-in" => "Ingresso",
            "Check-out" => "Uscita",
            "Orders" => "Ordini",
            "Sales" => "Vendite",
            "Expenses" => "Spese",
            "Expense" => "Spesa",
            "Refunds" => "Rimborsi",
            "Opening" => "Apertura",
            "Expected" => "Atteso",
            "Closing" => "Chiusura",
            "Variance" => "Differenza",
            "DRIVER DELIVERIES" => "CONSEGNE CORRIERE",
            "Generated" => "Generato",
            "Gross" => "Lordo",
            "Net" => "Netto",
            "Voids" => "Annulli",
            "Discounts" => "Sconti",
            "DELIVERIES" => "CONSEGNE",
            "DRIVER SUMMARY" => "RIEPILOGO CORRIERE",
            "Card Online" => "Carta online",
            "Delivery Fees" => "Spese consegna",
            "Starting" => "Inizio",
            "Starting Amount" => "Importo iniziale",
            "+ Cash" => "+ Contanti",
            "- Expenses" => "- Spese",
            "= To Return" => "= Da restituire",
            "Amount to be Returned" | "Return" => "Restituzione",
            "Actual Returned" => "Reso effettivo",
            "Canceled/Refunded" => "Annullato/Rimborsato",
            "SALES" => "VENDITE",
            "PAYMENTS" => "PAGAMENTI",
            "Tips" => "Mance",
            "Tips Received" => "Mance ricevute",
            "ORDER BREAKDOWN" => "RIPARTIZIONE ORDINI",
            "EXPENSE ANALYSIS" => "DETTAGLIO SPESE",
            "EXPENSES" => "SPESE",
            "PLATFORMS" => "PIATTAFORME",
            "Platforms Total" => "Totale piattaforme",
            "Collected" => "Incassato",
            "Total Expenses" => "Totale spese",
            "Dine-in" => "Al tavolo",
            "Takeaway" => "Asporto",
            "CASH DRAWER" => "CASSETTO CASSA",
            "STAFF" => "PERSONALE",
            "Cash Sales" => "Vendite contanti",
            "Platform Online" => "Piattaforma online",
            "Platform COD" => "Contrassegno piattaforma",
            "Rider tip" => "Mancia rider",
            "Order Code" => "Codice ordine",
            "Platform rider" => "Rider piattaforma",
            "Store driver" => "Vostro rider",
            "Cash on delivery" => "Contrassegno",
            "Cash payment" => "Pagamento in contanti",
            "Paid" => "Pagato",
            "Paid online" => "Pagato online",
            "Partial subtotal" => "Subtotale parziale",
            "Thank you for your order" => "Grazie per la preferenza",
            "Till Cash Sales" => "Contanti vendite cassa",
            "Net Driver Cash" => "Contanti corrieri netti",
            "All Cash Out" => "Tutte le uscite cassa",
            "Money In Drawer" => "Denaro nel cassetto",
            "Drawer" => "Cassa",
            "Card Sales" => "Vendite carta",
            "Cash Drops" => "Prelievi contanti",
            "Driver Given" => "Dato al corriere",
            "Driver Returned" => "Reso dal corriere",
            "Transferred Staff" => "Personale trasferito",
            "Transferred Staff Returns" => "Restituzioni personale trasferito",
            "Expected In Drawer" => "Atteso in cassa",
            "Counted Cash" => "Contanti contati",
            "Staff Payment" => "Pagamento personale",
            "Staff Payments" => "Pagamenti personale",
            "STAFF PAYMENT" => "PAGAMENTO PERSONALE",
            "STAFF PAYMENTS" => "PAGAMENTI PERSONALE",
            "Staff Payouts" => "Uscite personale",
            "Staff Payouts*" => "Uscite personale*",
            "STAFF PAYOUTS" => "USCITE PERSONALE",
            "Payout" => "Uscita",
            "Staff Payments*" => "Uscite personale*",
            "Informational only" => "Solo informativo",
            "KITCHEN TICKET" => "COMANDA CUCINA",
            "Phone" => "Tel.",
            "Road" => "Via",
            "Ringer" => "Citofono",
            "Postal" => "CAP",
            "No items" => "Nessun articolo",
            "No payment recorded" => "Nessun pagamento registrato",
            "Note" => "Nota",
            "Without" => "Senza",
            "Little" => "Poco",
            "Category" => "Categoria",
            "NOT A FISCAL RECEIPT" => "DOCUMENTO NON FISCALE",
            "REPAIR INTAKE" => "ACCETTAZIONE RIPARAZIONE",
            "Repair" => "Riparazione",
            "Device" => "Dispositivo",
            "Identifier" => "Identificativo",
            "Received on" => "Ricevuto il",
            "Due" => "Scadenza",
            "Branch" => "Punto vendita",
            "Contact" => "Contatto",
            "Ordinary expected" => "Atteso ordinario",
            "Gift card liability cash" => "Contanti passività carte regalo",
            "Currency" => "Valuta",
            "Close confirmed" => "Chiusura confermata",
            "Ordinary adjustment" => "Rettifica ordinaria",
            "Gift card drawer closes (confirmed)" => "Chiusure cassa carte regalo (confermate)",
            "COMPLETED" => "COMPLETATO",
            "CANCELED" => "ANNULLATO",
            "TEST ORDER" => "ORDINE DI PROVA",
            "PHONE SHIFTS" => "TURNI TELEFONI",
            "TIPS BY STAFF" => "MANCE PER DIPENDENTE",
            "Discarded corrections without money" => "Correzioni scartate senza movimento di denaro",
            "Collection" => "Incasso",
            "Mobile" => "Telefono",
            "Handover" => "Consegna",
            "Handed over" => "Consegnato",
            "To receive" => "Da ricevere",
            "Nothing to hand over" => "Niente da consegnare",
            "Not counted" => "Non contato",
            "Pending upload: closed on this till without a connection" => {
                "Invio in sospeso: chiuso su questa cassa senza connessione"
            }
            "NOT ON THE SERVER" => "NON SUL SERVER",
            "Payment" => "Pagamento",
            "Driver earning" => "Compenso autista",
            "Cash return" => "Restituzione contanti",
            "Record" => "Registrazione",
            _ => key,
        },
        // Albanian. Written with real `ë`/`ç`: raster receipts draw them as-is,
        // and the ESC/POS text path folds them to `e`/`c` (escpos::latin_fold).
        "sq" => match key {
            "Order" => "Porosia",
            "Type" => "Lloji",
            "Date" => "Data",
            "Table" => "Tavolina",
            "Customer" => "Klienti",
            "DELIVERY" => "DËRGESË",
            "DELIVERY SLIP" => "FLETË DËRGESE",
            "Driver" => "Korrieri",
            "Driver ID" => "ID e korrierit",
            "Address" => "Adresa",
            "City" => "Qyteti",
            "Postal Code" => "Kodi postar",
            "Floor" => "Kati",
            "Name on ringer" => "Emri te zilja",
            "ITEMS" => "ARTIKUJT",
            "TOTALS" => "TOTALET",
            "Subtotal" => "Nëntotali",
            "Discount" => "Ulje",
            "Tax" => "TVSH",
            "Of which VAT" => "Prej të cilave TVSH",
            "Delivery" => "Dërgesa",
            "Repairs" => "Riparime",
            "Tip" => "Bakshish",
            "TOTAL" => "TOTALI",
            "PAYMENT" => "PAGESA",
            "METHOD" => "MËNYRA",
            "Cash" => "Kesh",
            "Card" => "Kartë",
            "Received" => "Marrë",
            "Change" => "Kusuri",
            "Other" => "Tjetër",
            "Gift Card" => "Kartë dhuratë",
            "ADJUSTMENTS" => "RREGULLIME",
            "Void" => "Anulim",
            "Refund" => "Rimbursim",
            "VOID" => "ANULIM",
            "REFUND" => "RIMBURSIM",
            "Thank you" => "Faleminderit",
            "Thank you visit" => "Faleminderit për vizitën!",
            "Thank you preference" => "Faleminderit që na zgjodhët!",
            "Payment method" => "Mënyra e pagesës",
            "VAT" => "NIPT",
            "TAX_OFFICE" => "Zyra tatimore",
            "Shift" => "Turni",
            "Staff" => "Stafi",
            "SHIFT CHECKOUT" => "MBYLLJE TURNI",
            "Z REPORT" => "RAPORTI Z",
            "Role" => "Roli",
            "Cashier" => "Arkëtar",
            "Manager" => "Menaxher",
            "Kitchen" => "Kuzhina",
            "Server" => "Kamarier",
            "Shifts" => "Turnet",
            "Terminal" => "Terminali",
            "Check-in" => "Hyrja",
            "Check-out" => "Dalja",
            "Orders" => "Porosi",
            "Sales" => "Shitje",
            "Expenses" => "Shpenzime",
            "Expense" => "Shpenzim",
            "Refunds" => "Rimbursime",
            "Opening" => "Hapja",
            "Expected" => "Pritet",
            "Closing" => "Mbyllja",
            "Variance" => "Diferenca",
            "DRIVER DELIVERIES" => "DËRGESAT E KORRIERIT",
            "Generated" => "Krijuar",
            "Gross" => "Bruto",
            "Net" => "Neto",
            "Voids" => "Anulime",
            "Discounts" => "Ulje",
            "DELIVERIES" => "DËRGESA",
            "DRIVER SUMMARY" => "PËRMBLEDHJE KORRIERI",
            "Card Online" => "Kartë online",
            "Delivery Fees" => "Tarifat e dërgesës",
            "Starting" => "Fillimi",
            "Starting Amount" => "Shuma fillestare",
            "+ Cash" => "+ Kesh",
            "- Expenses" => "- Shpenzime",
            "= To Return" => "= Për t'u kthyer",
            "Amount to be Returned" | "Return" => "Për t'u kthyer",
            "Actual Returned" => "Kthyer realisht",
            "Canceled/Refunded" => "Anuluar/Rimbursuar",
            "SALES" => "SHITJET",
            "PAYMENTS" => "PAGESAT",
            "Tips" => "Bakshishe",
            "Tips Received" => "Bakshishe të marra",
            "ORDER BREAKDOWN" => "NDARJA E POROSIVE",
            "EXPENSE ANALYSIS" => "DETAJET E SHPENZIMEVE",
            "EXPENSES" => "SHPENZIMET",
            "PLATFORMS" => "PLATFORMAT",
            "Platforms Total" => "Totali i platformave",
            "Collected" => "Mbledhur",
            "Total Expenses" => "Shpenzimet gjithsej",
            "Dine-in" => "Në lokal",
            "Takeaway" => "Me vete",
            "CASH DRAWER" => "ARKA",
            "STAFF" => "STAFI",
            "Cash Sales" => "Shitje kesh",
            "Platform Online" => "Platformë online",
            "Platform COD" => "Platformë në dorëzim",
            "Rider tip" => "Bakshish korrieri",
            "Order Code" => "Kodi i porosisë",
            "Platform rider" => "Korrier i platformës",
            "Store driver" => "Korrieri i dyqanit",
            "Cash on delivery" => "Pagesë në dorëzim",
            "Cash payment" => "Pagesë kesh",
            "Paid" => "Paguar",
            "Paid online" => "Paguar online",
            "Partial subtotal" => "Nëntotal i pjesshëm",
            "Thank you for your order" => "Faleminderit për porosinë",
            "Till Cash Sales" => "Shitje kesh në arkë",
            "Net Driver Cash" => "Kesh neto nga korrierët",
            "All Cash Out" => "Gjithë daljet e keshit",
            "Money In Drawer" => "Para në arkë",
            "Drawer" => "Arka",
            "Card Sales" => "Shitje me kartë",
            "Cash Drops" => "Tërheqje keshi",
            "Driver Given" => "Dhënë korrierit",
            "Driver Returned" => "Kthyer nga korrieri",
            "Transferred Staff" => "Staf i transferuar",
            "Transferred Staff Returns" => "Kthime nga stafi i transferuar",
            "Expected In Drawer" => "Pritet në arkë",
            "Counted Cash" => "Kesh i numëruar",
            "Staff Payment" => "Pagesë stafi",
            "Staff Payments" => "Pagesa stafi",
            "STAFF PAYMENT" => "PAGESË STAFI",
            "STAFF PAYMENTS" => "PAGESA STAFI",
            "Staff Payouts" => "Dalje për stafin",
            "Staff Payouts*" => "Dalje për stafin*",
            "STAFF PAYOUTS" => "DALJE PËR STAFIN",
            "Payout" => "Dalje",
            "Staff Payments*" => "Dalje për stafin*",
            "Informational only" => "Vetëm për informacion",
            "KITCHEN TICKET" => "FLETË KUZHINE",
            "Phone" => "Tel.",
            "Road" => "Rruga",
            "Ringer" => "Zilja",
            "Postal" => "K. postar",
            "No items" => "S'ka artikuj",
            "No payment recorded" => "S'ka pagesë të regjistruar",
            "Note" => "Shënim",
            "Without" => "Pa",
            "Little" => "Pak",
            "Category" => "Kategoria",
            "NOT A FISCAL RECEIPT" => "NUK ËSHTË KUPON FISKAL",
            "REPAIR INTAKE" => "PRANIM PËR RIPARIM",
            "Repair" => "Riparimi",
            "Device" => "Pajisja",
            "Identifier" => "Identifikuesi",
            "Received on" => "Pranuar më",
            "Due" => "Afati",
            "Branch" => "Dega",
            "Contact" => "Kontakti",
            "Ordinary expected" => "Pritet i zakonshëm",
            "Gift card liability cash" => "Kesh i detyrimit të kartave dhuratë",
            "Currency" => "Monedha",
            "Close confirmed" => "Mbyllja u konfirmua",
            "Ordinary adjustment" => "Rregullim i zakonshëm",
            "Gift card drawer closes (confirmed)" => {
                "Mbyllje arke me karta dhuratë (të konfirmuara)"
            }
            "COMPLETED" => "PËRFUNDOI",
            "CANCELED" => "U ANULUA",
            "TEST ORDER" => "POROSI PROVË",
            "PHONE SHIFTS" => "TURNET NË TELEFON",
            "TIPS BY STAFF" => "BAKSHISHE SIPAS STAFIT",
            "Discarded corrections without money" => "Korrigjime të hedhura poshtë pa lëvizje parash",
            "Collection" => "Arkëtim",
            "Mobile" => "Telefoni",
            "Handover" => "Dorëzimi",
            "Handed over" => "U dorëzua",
            "To receive" => "Për t'u marrë",
            "Nothing to hand over" => "S'ka gjë për dorëzim",
            "Not counted" => "Pa u numëruar",
            "Pending upload: closed on this till without a connection" => {
                "Në pritje të dërgimit: u mbyll në këtë arkë pa lidhje"
            }
            "NOT ON THE SERVER" => "JO NË SERVER",
            "Payment" => "Pagesë",
            "Driver earning" => "Fitim i shoferit",
            "Cash return" => "Kthim parash",
            "Record" => "Regjistrim",
            _ => key,
        },
        _ => key,
    }
}

fn z_report_expense_reason<'a>(lang: &str, reason: &'a str) -> &'a str {
    if reason.trim().is_empty() {
        receipt_label(lang, "Expense")
    } else {
        reason
    }
}

fn z_report_staff_payment_total(staff: &ZReportStaffEntry) -> f64 {
    if staff.cash_amount != 0.0 || staff.card_amount != 0.0 || staff.twint_amount != 0.0 {
        staff.cash_amount + staff.card_amount + staff.twint_amount
    } else {
        staff.total_amount
    }
}

/// The printed handover state of a phone shift (founder rule 13/10/2026).
fn z_report_phone_handover_label(lang: &str, handover: &str) -> &'static str {
    receipt_label(
        lang,
        match handover {
            "received" => "Handed over",
            "pending" => "To receive",
            "none" => "Nothing to hand over",
            _ => "Not counted",
        },
    )
}

/// One phone shift of the Z staff section: its title (`name (role)`) and its
/// label/value rows, shared by the three renderers. No zero line prints
/// (coordinator review 14/10/2026): the phone and the handover state always
/// print; the orders, sales, cash, card, expected cash and the signed
/// variance only when they are not zero (a method the phone did not take
/// prints no row). The counted cash prints when not zero, and also as 0.00
/// when cash was expected, so the shortfall shows.
fn z_report_phone_shift_rows(
    lang: &str,
    shift: &ZReportPhoneShiftEntry,
    money: &dyn Fn(f64) -> String,
) -> (String, Vec<(String, String)>) {
    let title = format!("{} ({})", shift.name, receipt_role_text(lang, &shift.role));
    let mut rows = Vec::new();
    if !shift.phone.trim().is_empty() {
        rows.push((
            receipt_label(lang, "Mobile").to_string(),
            shift.phone.clone(),
        ));
    }
    if let Some(count) = shift.order_count.filter(|count| *count > 0) {
        rows.push((receipt_label(lang, "Orders").to_string(), count.to_string()));
    }
    for (label_key, amount) in [
        ("Sales", shift.sales_total),
        ("Cash", shift.cash_sales),
        ("Card", shift.card_sales),
    ] {
        if let Some(amount) = amount.filter(|amount| has_print_money(*amount)) {
            rows.push((receipt_label(lang, label_key).to_string(), money(amount)));
        }
    }
    let expected = shift
        .expected_cash
        .filter(|amount| has_print_money(*amount));
    if let Some(counted) = shift.counted_cash.filter(|amount| {
        has_print_money(*amount) || expected.is_some_and(|expected| expected > 0.0)
    }) {
        rows.push((
            receipt_label(lang, "Counted Cash").to_string(),
            money(counted),
        ));
    }
    if let Some(expected) = expected {
        rows.push((receipt_label(lang, "Expected").to_string(), money(expected)));
    }
    if let Some(variance) = shift
        .cash_variance
        .filter(|amount| has_print_money(*amount))
    {
        rows.push((
            receipt_label(lang, "Variance").to_string(),
            signed_money(variance, money),
        ));
    }
    for (key, amount) in kept_tip_totals(shift.kept_tips.as_ref())
        .into_iter()
        .flatten()
    {
        rows.push((receipt_label(lang, key).to_string(), money(amount)));
    }
    rows.push((
        receipt_label(lang, "Handover").to_string(),
        z_report_phone_handover_label(lang, &shift.handover).to_string(),
    ));
    (title, rows)
}

/// `HH:MM - HH:MM` of a phone shift on the store's clock.
fn z_report_phone_shift_time_range(
    shift: &ZReportPhoneShiftEntry,
    zone: Option<chrono_tz::Tz>,
) -> String {
    let at = |value: &Option<String>| {
        value
            .as_deref()
            .and_then(|value| format_time_hm(value, zone))
            .unwrap_or_else(|| "--:--".to_string())
    };
    format!("{} - {}", at(&shift.check_in), at(&shift.check_out))
}

fn z_report_staff_payment_detail_label(lang: &str, payment: &ZReportStaffPaymentEntry) -> String {
    let role = if payment.role.trim().is_empty() {
        String::new()
    } else {
        receipt_role_text(lang, &payment.role)
    };
    let staff_name = payment.staff_name.trim();

    if staff_name.is_empty() {
        receipt_label(lang, "Staff Payment").to_string()
    } else if role.is_empty() {
        staff_name.to_string()
    } else {
        format!("{} ({})", staff_name, role)
    }
}

/// The discarded attempt's declaration and actor, separate from Z money.
fn z_report_discarded_label(row: &serde_json::Value, lang: &str) -> String {
    let text = |key: &str| row[key].as_str().unwrap_or("\u{2014}");
    let action = receipt_label(
        lang,
        match text("action") {
            "refund" => "Refund",
            "collect" => "Collection",
            _ => "\u{2014}",
        },
    );
    let method = receipt_label(
        lang,
        match text("method") {
            "cash" => "Cash",
            "card" => "Card",
            _ => "\u{2014}",
        },
    );
    format!(
        "{} \u{00b7} {} \u{00b7} {} \u{00b7} {} \u{00b7} {}",
        text("orderNumber"),
        action,
        method,
        text("actorName"),
        text("at")
    )
}

/// The "Tips by staff" rows: stylists with a non-zero tip, as the Z stored them.
fn z_report_staff_tip_rows(doc: &ZReportDoc) -> Vec<&ZReportStaffTipEntry> {
    doc.staff_tips
        .iter()
        .filter(|tip| has_print_money(tip.amount))
        .collect()
}

fn z_report_total_expenses_including_staff(doc: &ZReportDoc) -> f64 {
    doc.expenses_total + doc.staff_payments_total
}

struct ZPlatformRow {
    label: String,
    amount: f64,
}

/// Rows for the Z slip's ΠΛΑΤΦΟΡΜΕΣ section (founder request 01/09/2026):
/// platform-fleet orders as count + bank-settled amount, own-driver orders
/// split into the cash/card actually collected (those also keep appearing in
/// the driver's own checkout section) and the money paid online (founder,
/// 20/12/2026: it was missing here). Returns (rows, section total).
fn z_report_platform_rows(doc: &ZReportDoc, lang: &str) -> (Vec<ZPlatformRow>, f64) {
    let mut rows = Vec::new();
    let mut total = 0.0_f64;
    for entry in &doc.platform_lines {
        let name = entry.platform.trim().to_uppercase();
        if name.is_empty() {
            continue;
        }
        // Platform-fleet orders: one line, count + bank-settled amount. No
        // cash/card split — the platform remits everything by bank transfer,
        // and a store never runs its own drivers for a platform-fleet
        // platform, so no ownership wording is needed (founder, 01/09/2026).
        if entry.fleet_orders > 0 || entry.fleet_amount != 0.0 {
            rows.push(ZPlatformRow {
                label: format!("{} ×{}", name, entry.fleet_orders),
                amount: entry.fleet_amount,
            });
            total += entry.fleet_amount;
        }
        // Own-driver orders: cash/card split, because this money must
        // reconcile with the drawer and the card terminal at close. The first
        // line carries the count; orders with no money print it at zero.
        let online = entry.vendor_online.unwrap_or(0.0);
        let no_other_money = entry.vendor_card == 0.0 && online == 0.0;
        let has_vendor_money = entry.vendor_cash != 0.0 || !no_other_money;
        if entry.vendor_orders > 0 || has_vendor_money {
            let mut count = format!(" ×{}", entry.vendor_orders);
            for (method, amount, prints) in [
                (
                    "Cash",
                    entry.vendor_cash,
                    entry.vendor_cash != 0.0 || no_other_money,
                ),
                ("Card", entry.vendor_card, entry.vendor_card != 0.0),
                ("Card Online", online, online != 0.0),
            ] {
                if !prints {
                    continue;
                }
                rows.push(ZPlatformRow {
                    label: format!(
                        "{name}{} · {}",
                        std::mem::take(&mut count),
                        receipt_label(lang, method)
                    ),
                    amount,
                });
                total += amount;
            }
        }
    }
    (rows, total)
}

fn non_empty_receipt_value(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn title_case_words(value: &str) -> String {
    let words = value
        .split(|ch: char| ch == '_' || ch == '-' || ch.is_whitespace())
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let mut chars = segment.chars();
            match chars.next() {
                Some(first) => {
                    let mut word = String::new();
                    word.extend(first.to_uppercase());
                    word.push_str(&chars.as_str().to_ascii_lowercase());
                    word
                }
                None => String::new(),
            }
        })
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    if words.is_empty() {
        "Staff".to_string()
    } else {
        words.join(" ")
    }
}

pub fn receipt_role_text(lang: &str, role_type: &str) -> String {
    let key = match role_type.trim().to_ascii_lowercase().as_str() {
        "cashier" => Some("Cashier"),
        "manager" => Some("Manager"),
        "driver" => Some("Driver"),
        "kitchen" => Some("Kitchen"),
        // A waiter is printed with the same word as a server.
        "server" | "waiter" => Some("Server"),
        "staff" | "" => Some("Staff"),
        _ => None,
    };
    key.map(|value| receipt_label(lang, value).to_string())
        .unwrap_or_else(|| title_case_words(role_type))
}

fn repair_checked_line(doc: &ZReportDoc, lang: &str) -> Option<String> {
    (doc.repair_checked_count > 0).then(|| {
        format!(
            "{} · {}",
            receipt_label(lang, "repairs.money.handCheck.reportLine"),
            doc.repair_checked_count
        )
    })
}

fn z_report_late_line(doc: &ZReportDoc, lang: &str) -> Option<String> {
    let count = doc.late_orders["count"].as_u64().filter(|n| *n > 0)?;
    let mut line =
        receipt_label(lang, "modals.zReport.lateOrders").replace("{{number}}", &count.to_string());
    for (field, label) in [("cash", "Cash"), ("card", "Card")] {
        if let Some(amount) = doc.late_orders[field].as_f64().filter(|v| *v != 0.0) {
            line.push_str(&format!(
                " · {} {}",
                receipt_label(lang, label),
                money(amount)
            ));
        }
    }
    Some(line)
}

fn z_report_shift_line(doc: &ZReportDoc, lang: &str) -> Option<(String, String)> {
    if let Some(shift_ref) = non_empty_receipt_value(&doc.shift_ref) {
        if !is_opaque_shift_reference(shift_ref) {
            return Some((
                receipt_label(lang, "Shift").to_string(),
                shift_ref.to_string(),
            ));
        }
    }
    doc.shift_count.filter(|count| *count > 0).map(|count| {
        let label = if count == 1 { "Shift" } else { "Shifts" };
        (receipt_label(lang, label).to_string(), count.to_string())
    })
}

fn is_opaque_shift_reference(value: &str) -> bool {
    let value = value.trim();
    if uuid::Uuid::parse_str(value).is_ok() {
        return true;
    }

    // Some older records prefixed the UUID (for example `shift-<uuid>`).
    // Keep readable references such as SHIFT-001, but suppress UUID suffixes.
    value
        .len()
        .checked_sub(36)
        .and_then(|offset| value.get(offset..))
        .is_some_and(|suffix| uuid::Uuid::parse_str(suffix).is_ok())
}

/// Translate an order type string (e.g. "pickup", "delivery", "dine_in", "takeaway")
/// to the configured receipt language. Returns an owned uppercase string.
fn translate_order_type(lang: &str, order_type: &str) -> String {
    let normalized = order_type.trim().to_ascii_lowercase().replace('-', "_");
    // «Υπηρεσίες» (founder 29/11/2026): a sale of services, in every receipt language.
    if normalized == "service" {
        return match lang {
            "el" => "\u{03A5}\u{03A0}\u{0397}\u{03A1}\u{0395}\u{03A3}\u{0399}\u{0395}\u{03A3}", // ΥΠΗΡΕΣΙΕΣ
            "de" => "DIENSTLEISTUNGEN",
            "fr" => "PRESTATIONS",
            "it" => "SERVIZI",
            "sq" => "SHËRBIME",
            _ => "SERVICES",
        }
        .to_string();
    }
    let translated = match lang {
        "el" => match normalized.as_str() {
            "pickup" => "\u{03A0}\u{0391}\u{03A1}\u{0391}\u{039B}\u{0391}\u{0392}\u{0397}", // ΠΑΡΑΛΑΒΗ
            "delivery" => "\u{03A0}\u{0391}\u{03A1}\u{0391}\u{0394}\u{039F}\u{03A3}\u{0397}", // ΠΑΡΑΔΟΣΗ
            "dine_in" => "\u{0395}\u{03A0}\u{0399}\u{03A4}\u{039F}\u{03A0}\u{039F}\u{03A5}", // ΕΠΙΤΟΠΟΥ
            "takeaway" => "TAKE AWAY",
            _ => return order_type.to_uppercase(),
        },
        "de" => match normalized.as_str() {
            "pickup" => "ABHOLUNG",
            "delivery" => "LIEFERUNG",
            "dine_in" => "VOR ORT",
            "takeaway" => "ZUM MITNEHMEN",
            _ => return order_type.to_uppercase(),
        },
        "fr" => match normalized.as_str() {
            "pickup" => "RETRAIT",
            "delivery" => "LIVRAISON",
            "dine_in" => "SUR PLACE",
            "takeaway" => "\u{00C0} EMPORTER",
            _ => return order_type.to_uppercase(),
        },
        "it" => match normalized.as_str() {
            "pickup" => "RITIRO",
            "delivery" => "CONSEGNA",
            "dine_in" => "AL TAVOLO",
            "takeaway" => "DA ASPORTO",
            _ => return order_type.to_uppercase(),
        },
        "sq" => match normalized.as_str() {
            "pickup" => "MARRJE NË LOKAL",
            "delivery" => "DËRGESË",
            "dine_in" => "NË LOKAL",
            "takeaway" => "ME VETE",
            _ => return order_type.to_uppercase(),
        },
        _ => return order_type.to_uppercase(),
    };
    translated.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderWarning {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct EscPosRender {
    pub bytes: Vec<u8>,
    pub warnings: Vec<RenderWarning>,
    pub body_mode: EscPosBodyMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscPosBodyMode {
    Text,
    RasterExact,
}

fn esc(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Extract a short display number from an order ID.
///
/// `"ORD-20260303-00019"` → `"00019"`
/// `"A-12"` → `"A-12"` (returned as-is if no ORD- prefix)
/// `"00019"` → `"00019"` (returned as-is)
fn extract_short_order_number(order_number: &str) -> &str {
    let s = order_number.trim();
    // Handle ORD-YYYYMMDD-NNNNN format: take the last segment after the last dash
    if s.starts_with("ORD-") || s.starts_with("ord-") {
        if let Some(pos) = s.rfind('-') {
            let suffix = &s[pos + 1..];
            if !suffix.is_empty() {
                return suffix;
            }
        }
    }
    s
}

fn driver_day_order_number(order_number: &str) -> String {
    let short = extract_short_order_number(order_number).trim_start_matches('#');
    short
        .parse::<u64>()
        .map(|number| format!("{number:03}"))
        .unwrap_or_else(|_| short.to_string())
}

fn driver_delivery_label(line: &DriverDeliveryLine) -> String {
    let address = line
        .delivery_address
        .as_deref()
        .map(str::trim)
        .filter(|address| !address.is_empty())
        .unwrap_or("—");
    let label = line
        .box_order_label
        .clone()
        .unwrap_or_else(|| driver_day_order_number(&line.order_number));
    format!("{label} {address}")
}

fn driver_payment_marker(lang: &str, payment_method: &str) -> String {
    let method = payment_method.trim().to_ascii_lowercase();
    // Paid to a platform online counts as card, as on the line above the list
    // (founder, 20/12/2026).
    let label = if method.contains("online") || method.contains("card") {
        receipt_label(lang, "Card")
    } else if method.contains("cash") {
        receipt_label(lang, "Cash")
    } else {
        receipt_label(lang, "Other")
    };
    format!("[{label}]")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DriverPaymentIcon {
    Cash,
    Card,
}

fn driver_payment_icons(payment_method: &str) -> &'static [DriverPaymentIcon] {
    let method = payment_method.trim().to_ascii_lowercase();
    if method.contains("mixed") || method.contains("split") {
        &[DriverPaymentIcon::Cash, DriverPaymentIcon::Card]
    } else if method.contains("cash") {
        &[DriverPaymentIcon::Cash]
    } else {
        &[DriverPaymentIcon::Card]
    }
}

fn driver_payment_icon_html(payment_method: &str) -> String {
    driver_payment_icons(payment_method)
        .iter()
        .map(|icon| match icon {
            DriverPaymentIcon::Cash => {
                r#"<svg class="payment-icon" data-payment-icon="cash" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="12" x="2" y="6" rx="2"></rect><circle cx="12" cy="12" r="2"></circle><path d="M6 12h.01M18 12h.01"></path></svg>"#
            }
            DriverPaymentIcon::Card => {
                r#"<svg class="payment-icon" data-payment-icon="card" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect width="20" height="14" x="2" y="5" rx="2"></rect><path d="M2 10h20"></path></svg>"#
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerEquationSign {
    Plain,
    Add,
    Signed,
    Subtract,
}

#[derive(Debug, Clone, Copy)]
struct DrawerEquationRow {
    label_key: &'static str,
    amount: f64,
    sign: DrawerEquationSign,
}

#[derive(Debug, PartialEq)]
struct ZReportSections {
    expenses: bool,
    delivery: bool,
    drivers: bool,
    waiters: bool,
    twint: bool,
}

/// Founder rule (13/10/2026): the Z and checkout slips print only what
/// happened. An optional money line prints when it carries money at cent
/// precision, so float noise never prints as "0.00" or "-0.00", and a
/// negative (reversed) amount is never hidden.
fn has_print_money(value: f64) -> bool {
    value.is_finite() && (value * 100.0).round() != 0.0
}

/// A signed amount: a variance or difference (founder, 13/10/2026; same rule
/// as Android's signedMoney) prints "+2.50" over, "-2.50" short and "0.00"
/// with no sign when the drawer balances. Drawer movements print through it
/// too, so a negative movement never prints "--5.00" or "+-5.00".
/// `format_absolute` places the currency as the rest of that print does.
fn signed_money(value: f64, format_absolute: impl Fn(f64) -> String) -> String {
    let cents = if value.is_finite() {
        (value * 100.0).round()
    } else {
        0.0
    };
    if cents > 0.0 {
        format!("+{}", format_absolute(cents / 100.0))
    } else if cents < 0.0 {
        format!("-{}", format_absolute(-cents / 100.0))
    } else {
        format_absolute(0.0)
    }
}

// The presentation-only policy of shared/reports/z-report-sections.ts, with
// one print rule on top (founder, 13/10/2026): a payment-method row prints
// only when it took payments, so an enabled TWINT plugin with no TWINT
// payment prints no TWINT row.
fn z_report_sections(doc: &ZReportDoc) -> ZReportSections {
    let drivers: Vec<_> = doc
        .staff_reports
        .iter()
        .filter(|s| s.role == "driver")
        .collect();
    let driver_money = doc.driver_cash_given.abs()
        + doc.driver_cash_returned.abs()
        + drivers
            .iter()
            .map(|s| {
                s.total_amount.abs()
                    + s.cash_amount.abs()
                    + s.card_amount.abs()
                    + s.twint_amount.abs()
                    + s.opening_cash.abs()
                    + s.staff_payment.abs()
                    + s.tips_received.abs()
            })
            .sum::<f64>();
    let delivery_enabled = doc
        .delivery_module_enabled
        .unwrap_or(doc.delivery_orders > 0 || !drivers.is_empty());
    ZReportSections {
        expenses: !doc.expense_lines.is_empty()
            || has_print_money(doc.expenses_total)
            || !doc.staff_payment_lines.is_empty()
            || has_print_money(doc.staff_payments_total),
        delivery: (delivery_enabled
            && (doc.delivery_orders > 0 || has_print_money(doc.delivery_sales)))
            || has_print_money(doc.delivery_sales),
        drivers: (delivery_enabled && !drivers.is_empty()) || has_print_money(driver_money),
        waiters: doc.staff_reports.iter().any(|s| s.role == "waiter"),
        twint: doc.twint_payment_count > 0 || has_print_money(doc.twint_sales),
    }
}

/// Order-type rows of the printed Z as (label key, orders, amount). Dine-in
/// needs the tables module and delivery the delivery module; an order type
/// that carries money always prints, and an empty one never does.
fn z_report_order_type_rows(doc: &ZReportDoc) -> Vec<(&'static str, i64, f64)> {
    let sections = z_report_sections(doc);
    let tables_enabled = doc.tables_module_enabled.unwrap_or(true);
    [
        (
            "Dine-in",
            doc.dine_in_orders,
            doc.dine_in_sales,
            (tables_enabled && doc.dine_in_orders > 0) || has_print_money(doc.dine_in_sales),
        ),
        (
            "Takeaway",
            doc.takeaway_orders,
            doc.takeaway_sales,
            doc.takeaway_orders > 0 || has_print_money(doc.takeaway_sales),
        ),
        (
            "Delivery",
            doc.delivery_orders,
            doc.delivery_sales,
            sections.delivery,
        ),
        (
            "Room service",
            doc.hotel_report
                .pointer("/sales/roomServiceOrders")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
            doc.hotel_report
                .pointer("/sales/roomServiceSales")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
            doc.hotel_report
                .pointer("/sales/roomServiceSales")
                .and_then(serde_json::Value::as_f64)
                .is_some_and(has_print_money),
        ),
        (
            "Drive-through",
            doc.hotel_report
                .pointer("/sales/driveThroughOrders")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
            doc.hotel_report
                .pointer("/sales/driveThroughSales")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
            doc.hotel_report
                .pointer("/sales/driveThroughSales")
                .and_then(serde_json::Value::as_f64)
                .is_some_and(has_print_money),
        ),
        (
            "Repairs",
            doc.repair_orders,
            doc.repair_sales,
            doc.repair_orders > 0 || has_print_money(doc.repair_sales),
        ),
        (
            // «Υπηρεσίες»: only a day with service sales prints it.
            "Services",
            doc.hotel_report
                .pointer("/sales/serviceOrders")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
            doc.hotel_report
                .pointer("/sales/serviceSales")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0),
            doc.hotel_report
                .pointer("/sales/serviceOrders")
                .and_then(serde_json::Value::as_i64)
                .is_some_and(|count| count > 0)
                || doc
                    .hotel_report
                    .pointer("/sales/serviceSales")
                    .and_then(serde_json::Value::as_f64)
                    .is_some_and(has_print_money),
        ),
    ]
    .into_iter()
    .filter(|(_, _, _, visible)| *visible)
    .map(|(label, count, amount, _)| (label, count, amount))
    .collect()
}

/// Payment-method rows of the printed Z as (label key, amount): only the
/// methods that took money that day. "TWINT" is a brand and stays as is.
fn z_report_payment_rows(doc: &ZReportDoc) -> Vec<(&'static str, f64)> {
    let sections = z_report_sections(doc);
    let mut rows = Vec::new();
    if has_print_money(doc.cash_sales) {
        rows.push(("Cash", doc.cash_sales));
    }
    if has_print_money(doc.card_sales) {
        rows.push(("Card", doc.card_sales));
    }
    if sections.twint {
        rows.push(("TWINT", doc.twint_sales));
    }
    if has_print_money(doc.platform_online_sales) {
        rows.push(("Platform Online", doc.platform_online_sales));
    }
    if has_print_money(doc.platform_cod_sales) {
        rows.push(("Platform COD", doc.platform_cod_sales));
    }
    for (key, label) in [
        ("chargedToRoom", "Charged to room"),
        ("roomChargesCollected", "Room charges collected"),
        ("accommodationTax", "Accommodation tax"),
    ] {
        let amount = doc.hotel_report["hotel"][key].as_f64().unwrap_or(0.0);
        if has_print_money(amount) {
            rows.push((label, amount));
        }
    }
    rows
}

pub(crate) fn z_report_payment_display_rows(doc: &ZReportDoc, lang: &str) -> Vec<(String, f64)> {
    let legacy = || {
        z_report_payment_rows(doc)
            .into_iter()
            .map(|(label, amount)| (receipt_label(lang, label).to_string(), amount))
            .collect()
    };
    let block = &doc.tender_reconciliation;
    if block["version"].as_i64() != Some(1) {
        return legacy();
    }
    let Some(lines) = block["lines"].as_array() else {
        return legacy();
    };
    let mut rows = Vec::new();
    for line in lines {
        let tender = match line["tender"].as_str() {
            Some("cash") => "Cash",
            Some("card") => "Card",
            Some("twint") => "TWINT",
            Some("other") => "Other",
            Some("platformOnline") => "Platform Online",
            Some("platformCod") => "Platform COD",
            _ => continue,
        };
        for (key, label) in [
            ("receivedCents", "Received"),
            ("refundedCents", "Refunded"),
            ("keptCents", "Kept"),
        ] {
            let Some(cents) = line[key].as_i64() else {
                continue;
            };
            rows.push((
                format!(
                    "{} / {}",
                    receipt_label(lang, tender),
                    receipt_label(lang, label)
                ),
                cents as f64 / 100.0,
            ));
        }
    }
    // Hotel movements remain separate from payment tenders.
    rows.extend(
        z_report_payment_rows(doc)
            .into_iter()
            .filter(|(label, _)| {
                matches!(
                    *label,
                    "Charged to room" | "Room charges collected" | "Accommodation tax"
                )
            })
            .map(|(label, amount)| (receipt_label(lang, label).to_string(), amount)),
    );
    rows
}

/// How a sales line of the printed Z shows its amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZSalesSign {
    /// As recorded.
    Plain,
    /// Taken off the gross: "-5.00" (a reversed one "+5.00").
    Deduction,
}

/// The sales lines of the printed Z in print order, as (label key, amount, sign). One Net on
/// both apps (founder, 14/10/2026), as Android: Gross (before discounts), each deduction that
/// happened, Net sales (VAT included), then the VAT the slips printed as "Of which VAT" and the
/// tips, each only when it is not zero.
/// Frozen VAT table; the same rows feed HTML, raster and raw ESC/POS.
fn z_report_vat_lines(
    doc: &ZReportDoc,
    lang: &str,
    money: impl Fn(f64) -> String,
) -> Vec<(String, String)> {
    if doc.tax_total <= 0.0 || !doc.vat_breakdown.is_object() {
        return vec![];
    }
    let mut out = vec![(receipt_label(lang, "VAT section").into(), String::new())];
    for (key, channel) in [("byRate", false), ("byChannel", true)] {
        for row in doc.vat_breakdown[key].as_array().into_iter().flatten() {
            let heading = if channel {
                let label = match row["channel"].as_str().unwrap_or("") {
                    "dine_in" => "Dine-in",
                    "takeaway" => "Take-away marker",
                    "own_delivery" => "Delivery marker",
                    "platform" => "Delivery platform",
                    _ => "Other",
                };
                format!(
                    "{} ({})",
                    receipt_label(lang, label),
                    row["orders"].as_i64().unwrap_or(0)
                )
            } else {
                row["vatRatePercent"]
                    .as_f64()
                    .map(|rate| format!("{rate} %"))
                    .unwrap_or_else(|| receipt_label(lang, "Rate not recorded").into())
            };
            out.push((heading, String::new()));
            for (field, label) in [
                ("netCents", "Net"),
                ("vatCents", "Tax"),
                ("grossCents", "Gross"),
            ] {
                out.push((
                    receipt_label(lang, label).into(),
                    money(row[field].as_f64().unwrap_or(0.0) / 100.0),
                ));
            }
        }
    }
    let tips = doc.vat_breakdown["tipsCents"].as_f64().unwrap_or(0.0);
    if tips != 0.0 {
        out.push((
            receipt_label(lang, "Tips outside VAT").into(),
            money(tips / 100.0),
        ));
    }
    out
}

fn z_report_sales_lines(doc: &ZReportDoc) -> Vec<(&'static str, f64, ZSalesSign)> {
    let mut lines = vec![("Gross", doc.gross_sales, ZSalesSign::Plain)];
    for (label_key, amount) in [
        ("Discounts", doc.discounts_total),
        ("Refunds", doc.refunds_total),
        ("Voids", doc.voids_total),
    ] {
        if has_print_money(amount) {
            lines.push((label_key, amount, ZSalesSign::Deduction));
        }
    }
    lines.push(("Net", doc.net_sales, ZSalesSign::Plain));
    for (label_key, amount) in [("Of which VAT", doc.tax_total), ("Tips", doc.tips_total)] {
        if has_print_money(amount) {
            lines.push((label_key, amount, ZSalesSign::Plain));
        }
    }
    lines
}

fn format_z_sales_amount(
    amount: f64,
    sign: ZSalesSign,
    format_amount: impl Fn(f64) -> String,
) -> String {
    match sign {
        ZSalesSign::Plain => format_amount(amount),
        ZSalesSign::Deduction => signed_money(-amount, format_amount),
    }
}

/// The payment-level total, printed only when money was collected.
fn z_report_collected(doc: &ZReportDoc) -> Option<f64> {
    doc.payment_coverage.filter(|value| has_print_money(*value))
}

fn z_report_visible_staff(doc: &ZReportDoc) -> Vec<&ZReportStaffEntry> {
    let sections = z_report_sections(doc);
    doc.staff_reports
        .iter()
        .filter(|s| match s.role.as_str() {
            "driver" => sections.drivers,
            "waiter" => sections.waiters,
            _ => true,
        })
        .collect()
}

fn z_report_drawer_equation_rows(doc: &ZReportDoc) -> Vec<DrawerEquationRow> {
    let net_driver_cash = doc.driver_cash_returned - doc.driver_cash_given;
    let all_cash_out = doc.drawer_refunds_total.unwrap_or(doc.refunds_total)
        + doc.drawer_expenses_total.unwrap_or(doc.expenses_total)
        + doc.cash_drops
        + doc.staff_payments_total;

    vec![
        DrawerEquationRow {
            label_key: "Opening",
            amount: doc.opening_cash,
            sign: DrawerEquationSign::Plain,
        },
        DrawerEquationRow {
            label_key: "Till Cash Sales",
            amount: doc.drawer_cash_sales.unwrap_or(doc.cash_sales),
            sign: DrawerEquationSign::Add,
        },
        DrawerEquationRow {
            label_key: "Net Driver Cash",
            amount: net_driver_cash,
            sign: DrawerEquationSign::Signed,
        },
        DrawerEquationRow {
            label_key: "All Cash Out",
            amount: all_cash_out,
            sign: DrawerEquationSign::Subtract,
        },
    ]
    .into_iter()
    // The opening float always prints; every other term only when non-zero
    // (founder, 13/10/2026), so the arithmetic shows what moved the drawer.
    .filter(|row| row.label_key == "Opening" || has_print_money(row.amount))
    .collect()
}

/// The lines of the printed Z the export must show the same way, as
/// `(key, cents or count)` with the keys of
/// `shared/reports/__fixtures__/z-report-golden.json`
/// (`printComparableKeys.desktop`). Read off the rules the three Z renders
/// (HTML, raster, ESC/POS text) print through. The drawer's other terms
/// (net driver cash, all cash out) print as one equation and compare as none.
#[cfg(test)]
pub(crate) fn z_report_print_comparable_lines(doc: &ZReportDoc) -> Vec<(&'static str, i64)> {
    let cents = |amount: f64| crate::money::Cents::round_half_even(amount).as_i64();
    let mut lines = vec![
        ("sales.orders", doc.total_orders),
        ("sales.gross", cents(doc.gross_sales)),
        ("sales.net", cents(doc.net_sales)),
    ];
    for (key, amount) in [
        ("sales.vatIncluded", doc.tax_total),
        ("sales.refunds", doc.refunds_total),
        ("sales.voids", doc.voids_total),
        ("sales.discounts", doc.discounts_total),
        ("sales.tips", doc.tips_total),
    ] {
        if has_print_money(amount) {
            lines.push((key, cents(amount)));
        }
    }
    for (label_key, amount) in z_report_payment_rows(doc) {
        let key = match label_key {
            "Cash" => "payments.cash",
            "Card" => "payments.card",
            "TWINT" => "payments.twint",
            "Platform Online" => "payments.platformOnline",
            "Platform COD" => "payments.platformCod",
            "Charged to room" => "hotel.chargedToRoom",
            "Room charges collected" => "hotel.roomChargesCollected",
            "Accommodation tax" => "hotel.accommodationTax",
            other => panic!("payment row {other:?} has no comparable key"),
        };
        lines.push((key, cents(amount)));
    }
    if let Some(collected) = z_report_collected(doc) {
        lines.push(("payments.collected", cents(collected)));
    }
    for (label_key, _, amount) in z_report_order_type_rows(doc) {
        let key = match label_key {
            "Dine-in" => "orderTypes.dineIn",
            "Takeaway" => "orderTypes.takeaway",
            "Delivery" => "orderTypes.delivery",
            "Repairs" => "orderTypes.repairs",
            "Room service" => "orderTypes.roomService",
            "Drive-through" => "orderTypes.driveThrough",
            // «Υπηρεσίες»: the shared document's `orderTypes.services`.
            "Services" => "orderTypes.services",
            other => panic!("order type row {other:?} has no comparable key"),
        };
        lines.push((key, cents(amount)));
    }
    let (platform_rows, platform_total) = z_report_platform_rows(doc, "en");
    if !platform_rows.is_empty() {
        lines.push(("platforms.total", cents(platform_total)));
    }
    for row in z_report_drawer_equation_rows(doc) {
        match row.label_key {
            "Opening" => lines.push(("drawer.opening", cents(row.amount))),
            "Till Cash Sales" => lines.push(("drawer.cashSales", cents(row.amount))),
            _ => {}
        }
    }
    lines.push(("drawer.expected", cents(doc.expected_cash)));
    lines.push(("drawer.counted", cents(doc.closing_cash)));
    lines.push(("drawer.variance", cents(doc.cash_variance)));
    lines
}

fn format_drawer_equation_amount(
    row: DrawerEquationRow,
    format_absolute: impl Fn(f64) -> String,
) -> String {
    // The sign follows the drawer movement, so a negative "add" prints "-"
    // and a negative "subtract" prints "+", never "+-" or "--".
    match row.sign {
        DrawerEquationSign::Plain => {
            if has_print_money(row.amount) && row.amount < 0.0 {
                format!("-{}", format_absolute(row.amount.abs()))
            } else {
                format_absolute(printable_money_value(row.amount).abs())
            }
        }
        DrawerEquationSign::Add | DrawerEquationSign::Signed => {
            signed_money(row.amount, format_absolute)
        }
        DrawerEquationSign::Subtract => signed_money(-row.amount, format_absolute),
    }
}

/// Integer cents formatted with a gift-card close's own currency code
/// ("143.45 €"). Gift close amounts never pass through `f64` and never borrow
/// the terminal's configured currency symbol.
fn gift_close_amount(cents: i64, currency: &str, comma: bool) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let magnitude = cents.unsigned_abs();
    let separator = if comma { ',' } else { '.' };
    let amount = format!("{sign}{}{separator}{:02}", magnitude / 100, magnitude % 100);
    match non_empty_receipt_value(currency) {
        Some(code) => format!("{amount}{}", printed_currency_suffix(code)),
        None => amount,
    }
}

/// A gift-close drawer movement: like `gift_close_amount`, with an explicit `+`
/// when the movement adds cash to the drawer.
fn gift_close_movement(cents: i64, currency: &str, comma: bool) -> String {
    let amount = gift_close_amount(cents, currency, comma);
    if cents < 0 {
        amount
    } else {
        format!("+{amount}")
    }
}

/// A gift-close variance: "+3.45 €" over, "-3.45 €" short, "0.00 €"
/// balanced (founder, 13/10/2026; same rule as Android).
fn gift_close_variance(cents: i64, currency: &str, comma: bool) -> String {
    let amount = gift_close_amount(cents, currency, comma);
    if cents > 0 {
        format!("+{amount}")
    } else {
        amount
    }
}

/// One printed row of a confirmed gift-card drawer close.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GiftCloseRow {
    label_key: &'static str,
    value: String,
    emphasize: bool,
    rule_before: bool,
}

impl GiftCloseRow {
    fn plain(label_key: &'static str, value: String) -> Self {
        Self {
            label_key,
            value,
            emphasize: false,
            rule_before: false,
        }
    }
}

/// Drawer reconciliation rows of one confirmed gift-card close, in print order.
/// On a gift-bound checkout they replace the generic expected/counted/variance
/// lines. The gift liability cash is a separately labelled drawer movement
/// (liability funding): it is never folded into sales, tenders or tax.
fn gift_close_rows(
    line: &GiftCloseDrawerLine,
    comma: bool,
    zone: Option<chrono_tz::Tz>,
) -> Vec<GiftCloseRow> {
    let currency = line.currency.as_str();
    let mut rows = vec![
        GiftCloseRow::plain(
            "Ordinary expected",
            gift_close_amount(line.ordinary_expected_cents, currency, comma),
        ),
        GiftCloseRow::plain(
            "Gift card liability cash",
            gift_close_movement(line.gift_liability_cash_cents, currency, comma),
        ),
        GiftCloseRow {
            emphasize: true,
            rule_before: true,
            ..GiftCloseRow::plain(
                "Expected",
                gift_close_amount(line.expected_cents, currency, comma),
            )
        },
        GiftCloseRow::plain(
            "Counted Cash",
            gift_close_amount(line.counted_cents, currency, comma),
        ),
        GiftCloseRow::plain(
            "Variance",
            gift_close_variance(line.variance_cents, currency, comma),
        ),
    ];
    if let Some(code) = non_empty_receipt_value(currency) {
        rows.push(GiftCloseRow::plain("Currency", code.to_string()));
    }
    if let Some(closed_at) = non_empty_receipt_value(&line.canonical_closed_at) {
        rows.push(GiftCloseRow::plain(
            "Close confirmed",
            format_datetime_human(closed_at, zone),
        ));
    }
    rows
}

/// A Z report that carries confirmed gift-card drawer closes. Ordinary reports
/// (no lines, zero cents) keep their unchanged layout.
fn z_report_has_gift_close(doc: &ZReportDoc) -> bool {
    !doc.gift_close_lines.is_empty()
        || doc.gift_liability_cash_cents != 0
        || doc.gift_ordinary_adjustment_cents != 0
}

/// Currency code shared by every gift close of a Z report. Empty when the closes
/// disagree or none is listed, so an aggregate never borrows the terminal's
/// currency symbol.
fn z_report_gift_currency(doc: &ZReportDoc) -> &str {
    let mut codes = doc.gift_close_lines.iter().map(|line| line.currency.trim());
    match codes.next() {
        Some(first) if codes.all(|code| code == first) => first,
        _ => "",
    }
}

/// Aggregate gift-close rows of the Z cash-drawer equation, printed after the
/// ordinary movements so that every row sums to the canonical expected cash.
/// Empty for an ordinary Z report.
fn z_report_gift_drawer_rows(doc: &ZReportDoc, comma: bool) -> Vec<GiftCloseRow> {
    if !z_report_has_gift_close(doc) {
        return Vec::new();
    }
    let currency = z_report_gift_currency(doc);
    let mut rows = Vec::new();
    // A zero movement adds nothing to the drawer sum and is left out.
    if doc.gift_liability_cash_cents != 0 {
        rows.push(GiftCloseRow::plain(
            "Gift card liability cash",
            gift_close_movement(doc.gift_liability_cash_cents, currency, comma),
        ));
    }
    if doc.gift_ordinary_adjustment_cents != 0 {
        rows.push(GiftCloseRow::plain(
            "Ordinary adjustment",
            gift_close_movement(doc.gift_ordinary_adjustment_cents, currency, comma),
        ));
    }
    rows
}

fn gift_close_staff_name(line: &GiftCloseDrawerLine) -> Option<&str> {
    line.staff_name.as_deref().and_then(non_empty_receipt_value)
}

fn gift_close_rows_html(rows: Vec<GiftCloseRow>, lang: &str) -> String {
    let mut html = String::new();
    for row in rows {
        if row.rule_before {
            html.push_str("<hr/>");
        }
        let tag = if row.emphasize { "strong" } else { "span" };
        html.push_str(&format!(
            "<div class=\"line\"><{tag}>{}</{tag}><{tag}>{}</{tag}></div>",
            esc(receipt_label(lang, row.label_key)),
            esc(&row.value),
        ));
    }
    html
}

/// "Gift card drawer closes (confirmed)" section of a Z report: one block per
/// confirmed original. Empty for an ordinary Z report.
fn z_report_gift_close_section_html(
    doc: &ZReportDoc,
    lang: &str,
    zone: Option<chrono_tz::Tz>,
) -> String {
    if doc.gift_close_lines.is_empty() {
        return String::new();
    }
    let mut html = format!(
        "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
        esc(receipt_label(lang, "Gift card drawer closes (confirmed)")),
    );
    for (index, line) in doc.gift_close_lines.iter().enumerate() {
        if index > 0 {
            html.push_str("<hr/>");
        }
        if let Some(staff_name) = gift_close_staff_name(line) {
            html.push_str(&format!(
                "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                esc(receipt_label(lang, "Staff")),
                esc(staff_name),
            ));
        }
        html.push_str(&gift_close_rows_html(
            gift_close_rows(line, false, zone),
            lang,
        ));
    }
    html.push_str("</div>");
    html
}

/// A value that rounds to zero cents prints as "0.00", never "-0.00".
fn printable_money_value(value: f64) -> f64 {
    if value.is_finite() && (value * 100.0).round() == 0.0 {
        0.0
    } else {
        value
    }
}

fn money(value: f64) -> String {
    format!("{:.2}", printable_money_value(value))
}

/// Format a monetary value using comma as decimal separator (e.g. Greek locale).
fn money_locale(value: f64, comma: bool) -> String {
    let s = format!("{:.2}", printable_money_value(value));
    if comma {
        s.replace('.', ",")
    } else {
        s
    }
}

fn qty(value: f64) -> String {
    if (value.round() - value).abs() < f64::EPSILON {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
    }
}

fn money_with_currency(value: f64, symbol: &str) -> String {
    if symbol.is_empty() {
        money(value)
    } else {
        format!("{}{}", money(value), symbol)
    }
}

fn money_with_currency_locale(value: f64, symbol: &str, comma: bool) -> String {
    let amount = money_locale(value, comma);
    if symbol.is_empty() {
        amount
    } else {
        format!("{}{}", amount, symbol)
    }
}

fn is_known_euro_character_set(character_set: &str) -> bool {
    matches!(
        character_set.trim().to_ascii_uppercase().as_str(),
        "PC437_USA"
            | "PC737_GREEK"
            | "PC850_MULTILINGUAL"
            | "PC852_LATIN2"
            | "PC866_CYRILLIC"
            | "PC1252_LATIN1"
            | "PC851_GREEK"
            | "PC869_GREEK"
    )
}

/// Display-only currency suffix. Stored and transported currencies stay ISO codes.
pub(crate) fn printed_currency_suffix(code: &str) -> String {
    let code = code.trim().to_ascii_uppercase();
    if code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return " ?".to_string();
    }
    if code == "EUR" {
        " €".to_string()
    } else {
        format!(" {code}")
    }
}

/// Normalize currency symbol rendering for ESC/POS compatibility.
///
/// Euro (`€`) is preferred, but when printer/code-page support is not
/// confidently known, fallback to ASCII `EUR` to avoid mojibake.
pub fn normalize_currency_symbol_for_layout(
    symbol: &str,
    character_set: &str,
    escpos_code_page: Option<u8>,
    brand: crate::printers::PrinterBrand,
) -> String {
    if !symbol.contains('€') {
        return symbol.to_string();
    }

    let charset_supported = is_known_euro_character_set(character_set);
    let brand_supported = !matches!(brand, crate::printers::PrinterBrand::Unknown);
    let code_page_supported = match escpos_code_page {
        Some(page) => resolve_auto_code_page(brand, character_set)
            .map(|expected| expected == page)
            .unwrap_or(false),
        None => true,
    };

    if charset_supported && brand_supported && code_page_supported {
        symbol.to_string()
    } else {
        symbol.replace('€', "EUR")
    }
}

fn header_primary_line(cfg: &LayoutConfig) -> &str {
    let org = cfg.organization_name.trim();
    if let Some(branch) = cfg
        .store_subtitle
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != org && !value.eq_ignore_ascii_case(org))
    {
        branch
    } else {
        org
    }
}

fn append_html_header_block(
    body: &mut String,
    cfg: &LayoutConfig,
    lang: &str,
    include_logo_placeholder: bool,
    customer_receipt: bool,
) {
    // Logo area
    if include_logo_placeholder && cfg.show_logo {
        body.push_str("<div class=\"logo-area\"><div class=\"logo-circle\">");
        if let Some(url) = cfg
            .logo_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            body.push_str(&format!("<img src=\"{}\" alt=\"Logo\"/>", esc(url)));
        } else {
            // Text fallback: use first significant word of org name
            let org = cfg.organization_name.trim();
            let abbreviation = org
                .split_whitespace()
                .next()
                .unwrap_or(org)
                .chars()
                .take(8)
                .collect::<String>();
            body.push_str(&format!(
                "<span class=\"logo-text\">{}</span>",
                esc(&abbreviation)
            ));
        }
        body.push_str("</div></div>");
    }

    // Branch info
    body.push_str("<div class=\"branch-info\">");

    let primary_line = header_primary_line(cfg);
    body.push_str(&format!(
        "<div class=\"store-name\">{}</div>",
        esc(primary_line)
    ));

    if let Some(label) = cfg
        .copy_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        body.push_str(&format!(
            "<div style=\"font-size:9px;color:#888\">{}</div>",
            esc(label)
        ));
    }

    // Subtitle (e.g. "la crêperie")
    if let Some(subtitle) = cfg
        .store_subtitle
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let org = cfg.organization_name.trim();
        // Only show subtitle if it's different from the org name
        if !subtitle.eq_ignore_ascii_case(org) {
            body.push_str(&format!("<div class=\"store-sub\">{}</div>", esc(subtitle)));
        }
    }

    // Store details (address, phone, vat)
    let mut detail_parts: Vec<String> = Vec::new();

    if let Some(address) = cfg
        .store_address
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        detail_parts.push(esc(address));
    }

    if let Some(phone) = cfg
        .store_phone
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let phone_label = receipt_label(lang, "Phone");
        detail_parts.push(format!("{}: {}", esc(phone_label), esc(phone)));
    }

    // VAT and tax office on same line if both exist
    let vat = cfg
        .vat_number
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let tax = cfg
        .tax_office
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let vat_number_text = |number| {
        if customer_receipt {
            receipt_vat_number(cfg, number)
        } else {
            format!("{}: {number}", receipt_label(lang, "VAT"))
        }
    };
    match (vat, tax) {
        (Some(v), Some(t)) => {
            detail_parts.push(format!(
                "{} &nbsp;|&nbsp; {}: {}",
                esc(&vat_number_text(v)),
                esc(receipt_label(lang, "TAX_OFFICE")),
                esc(t)
            ));
        }
        (Some(v), None) => {
            detail_parts.push(esc(&vat_number_text(v)));
        }
        (None, Some(t)) => {
            detail_parts.push(format!(
                "{}: {}",
                esc(receipt_label(lang, "TAX_OFFICE")),
                esc(t)
            ));
        }
        (None, None) => {}
    }

    if !detail_parts.is_empty() {
        body.push_str(&format!(
            "<div class=\"store-detail\">{}</div>",
            detail_parts.join("<br>")
        ));
    }

    body.push_str("</div>"); // close branch-info
}

/// Format a stored timestamp as `DD/MM/YYYY HH:MM` on the store's clock
/// (`LayoutConfig::store_time_zone`; `None`: the device's). Text without an
/// offset is SQLite's `datetime('now')`, which is UTC. Unparseable text prints
/// as given.
fn format_datetime_human(iso: &str, zone: Option<chrono_tz::Tz>) -> String {
    crate::store_time::format_stored(iso, zone, "%d/%m/%Y %H:%M").unwrap_or_else(|| iso.to_string())
}

/// Format a stored timestamp as `HH:MM` on the store's clock, as
/// `format_datetime_human` does.
///
/// The Z slip printed each staff member's shift times by slicing the stored
/// UTC text, so a Greek store saw them three hours early (field incident).
fn format_time_hm(iso: &str, zone: Option<chrono_tz::Tz>) -> Option<String> {
    crate::store_time::format_stored(iso, zone, "%H:%M")
}

fn should_render_shift_checkout_driver_summary(doc: &ShiftCheckoutDoc) -> bool {
    doc.role_type == "driver"
}

fn should_render_shift_checkout_cashier_summary(doc: &ShiftCheckoutDoc) -> bool {
    matches!(doc.role_type.as_str(), "cashier" | "manager")
}

fn should_render_minimal_shift_checkout(doc: &ShiftCheckoutDoc) -> bool {
    crate::shifts::is_non_financial_shift_role(&doc.role_type)
}

fn kept_tip_totals(tips: Option<&crate::kept_tips::Snapshot>) -> [Option<(&'static str, f64)>; 2] {
    let money = |cents| crate::money::Cents::new(cents).to_f64_dp2();
    [
        tips.filter(|tips| tips.total_cents > 0)
            .map(|tips| ("Tips kept", money(tips.total_cents))),
        tips.filter(|tips| tips.payout_cents > 0)
            .map(|tips| ("Drawer payout", money(tips.payout_cents))),
    ]
}

fn waiter_checkout_tip_rows(
    lang: &str,
    tips: Option<&crate::kept_tips::Snapshot>,
) -> Vec<(String, f64)> {
    let Some(tips) = tips else {
        return Vec::new();
    };
    let mut rows: Vec<_> = tips
        .lines
        .iter()
        .map(|line| {
            let label = line
                .table_code
                .as_ref()
                .or(line.order_number.as_ref())
                .map(String::as_str)
                .unwrap_or("—");
            (
                label.to_owned(),
                crate::money::Cents::new(line.cents).to_f64_dp2(),
            )
        })
        .collect();
    rows.extend(
        kept_tip_totals(Some(tips))
            .into_iter()
            .flatten()
            .map(|(key, amount)| (receipt_label(lang, key).to_string(), amount)),
    );
    rows
}

fn z_report_shift_tip_rows(staff: &ZReportStaffEntry) -> impl Iterator<Item = (&'static str, f64)> {
    let kept_tips = staff.driver_kept_tips.filter(|amount| *amount > 0.0);
    let tips = kept_tips
        .map(|amount| ("Tips kept by the driver", amount))
        .or_else(|| {
            has_print_money(staff.tips_received).then_some(("Tips Received", staff.tips_received))
        });
    let payout = staff
        .driver_drawer_payout
        .filter(|amount| *amount > 0.0)
        .map(|amount| ("Drawer payout", amount));
    tips.into_iter().chain(payout).chain(
        kept_tip_totals(staff.waiter_kept_tips.as_ref())
            .into_iter()
            .flatten(),
    )
}

fn shift_checkout_tips_received(doc: &ShiftCheckoutDoc) -> f64 {
    if doc.tips_received > 0.0 {
        doc.tips_received
    } else {
        doc.total_tips
    }
}

fn driver_shift_checkout_variance(doc: &ShiftCheckoutDoc) -> Option<f64> {
    doc.variance_amount.or_else(|| {
        doc.closing_amount
            .map(|closing| ((closing - doc.amount_to_return) * 100.0).round() / 100.0)
    })
}

/// How strongly a driver's checkout row prints.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RowStrength {
    Plain,
    Strong,
    Total,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DriverCheckoutRow {
    label_key: &'static str,
    /// How many orders the amount comes from.
    orders: Option<i64>,
    amount: f64,
    strength: RowStrength,
}

impl DriverCheckoutRow {
    fn plain(label_key: &'static str, amount: f64) -> Self {
        Self {
            label_key,
            orders: None,
            amount,
            strength: RowStrength::Plain,
        }
    }

    fn counted(label_key: &'static str, orders: i64, amount: f64) -> Self {
        Self {
            orders: Some(orders),
            ..Self::plain(label_key, amount)
        }
    }

    /// `12 DELIVERIES`, `Card: 10`, `Starting Amount`.
    fn label(&self, lang: &str) -> String {
        let label = receipt_label(lang, self.label_key);
        match self.orders {
            Some(1) if self.label_key == "DELIVERIES" => {
                format!("1 {}", receipt_label(lang, "DELIVERY"))
            }
            Some(orders) if self.label_key == "DELIVERIES" => format!("{orders} {label}"),
            Some(orders) => format!("{label}: {orders}"),
            None if self.label_key == "Drawer payout" => format!("{label}:"),
            None => label.to_string(),
        }
    }

    /// The image prints put a colon after a label that has no number.
    fn label_with_colon(&self, lang: &str) -> String {
        let label = self.label(lang);
        if self.orders.is_some() || label.ends_with(':') {
            label
        } else {
            format!("{label}:")
        }
    }

    /// The variance prints its sign; every other row prints as it is.
    fn format(&self, money: impl Fn(f64) -> String) -> String {
        if self.label_key == "Variance" {
            signed_money(self.amount, &money)
        } else {
            money(self.amount)
        }
    }
}

fn driver_kept_tip_label(lang: &str, line: &crate::shifts::DriverKeptTipLine) -> String {
    let source = match line.source.as_str() {
        "box" => "BOX",
        "efood" => "efood",
        "wolt" => "Wolt",
        _ => receipt_label(lang, "Phone order source"),
    };
    let methods = line
        .payment_methods
        .iter()
        .filter_map(|method| match method.as_str() {
            "cash" => Some(receipt_label(lang, "Cash")),
            "card" => Some(receipt_label(lang, "Card")),
            "online" => Some(receipt_label(lang, "Online")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" / ");
    format!("{} · {source} · {methods}", line.order_number)
}

/// A driver's checkout, each amount once, for their slip and their part of the
/// Z (founder, 20/12/2026: cash and card each printed twice, and the two did
/// not agree). What the deliveries brought in comes first, with every card in
/// one line («όλα τα κάρτα σε ένα»); then the cash the driver hands over.
///
/// The deliveries, the starting amount and the return always print; the rest
/// only when non-zero (founder, 13/10/2026). Nothing under the starting amount
/// is computed from money the driver did not collect.
fn driver_checkout_rows(figures: &DriverCheckoutFigures) -> Vec<DriverCheckoutRow> {
    let collections = &figures.collections;
    let mut rows = vec![DriverCheckoutRow {
        strength: RowStrength::Strong,
        ..DriverCheckoutRow::counted("DELIVERIES", collections.deliveries, collections.total)
    }];
    rows.extend(collections.tenders.iter().map(|line| {
        let label_key = match line.tender.as_str() {
            "card" => "Card",
            "cash" => "Cash",
            "twint" => "TWINT",
            _ => "Other",
        };
        DriverCheckoutRow::counted(label_key, line.orders, line.amount)
    }));
    rows.extend(
        collections
            .cancelled
            .iter()
            .map(|line| DriverCheckoutRow::counted("Canceled/Refunded", line.orders, line.amount))
            .filter(|row| has_print_money(row.amount)),
    );

    rows.push(DriverCheckoutRow::plain(
        "Starting Amount",
        figures.opening_amount,
    ));
    rows.extend(
        [
            DriverCheckoutRow::plain("Expenses", -figures.total_expenses),
            DriverCheckoutRow::plain("Tips kept", -figures.kept_tips),
        ]
        .into_iter()
        .filter(|row| has_print_money(row.amount)),
    );
    rows.push(DriverCheckoutRow {
        strength: RowStrength::Total,
        ..match figures.drawer_payout {
            Some(payout) => DriverCheckoutRow::plain("Drawer payout", payout),
            None => DriverCheckoutRow::plain("Return", figures.amount_to_return),
        }
    });
    if figures.drawer_payout.is_none() {
        rows.extend(
            figures
                .actual_returned
                .map(|actual| DriverCheckoutRow::plain("Actual Returned", actual)),
        );
    }
    rows.extend(
        figures
            .variance
            .map(|variance| DriverCheckoutRow::plain("Variance", variance)),
    );
    rows
}

fn driver_checkout_row_html(lang: &str, row: &DriverCheckoutRow, decimal_comma: bool) -> String {
    let tag = match row.strength {
        RowStrength::Plain => "span",
        RowStrength::Strong | RowStrength::Total => "strong",
    };
    format!(
        "<div class=\"line\"><{tag}>{}</{tag}><{tag}>{}</{tag}></div>",
        esc(&row.label(lang)),
        row.format(|amount| money_locale(amount, decimal_comma)),
    )
}

fn emit_driver_checkout_row(
    builder: &mut EscPosBuilder,
    lang: &str,
    row: &DriverCheckoutRow,
    decimal_comma: bool,
    width: usize,
) {
    let emit = if row.strength == RowStrength::Plain {
        emit_pair
    } else {
        emit_pair_bold
    };
    emit(
        builder,
        &row.label(lang),
        &row.format(|amount| money_locale(amount, decimal_comma)),
        width,
    );
}

fn shift_checkout_driver_figures(doc: &ShiftCheckoutDoc) -> DriverCheckoutFigures {
    DriverCheckoutFigures {
        collections: doc.driver_collections.clone(),
        opening_amount: doc.opening_amount,
        total_expenses: doc.total_expenses,
        kept_tips: shift_checkout_tips_received(doc),
        amount_to_return: doc.amount_to_return,
        drawer_payout: doc.driver_drawer_payout,
        actual_returned: doc.closing_amount,
        variance: driver_shift_checkout_variance(doc),
    }
}

/// How a checkout row prints its value.
#[derive(Debug, Clone, Copy, PartialEq)]
enum CheckoutValue {
    Count(i64),
    Money(f64),
    /// Money leaving the drawer, printed with a leading `-`.
    Out(f64),
    /// Money entering the drawer, printed with a leading `+`.
    In(f64),
    /// A variance: `+` over, `-` short, no sign at zero.
    Signed(f64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct CheckoutRow {
    label_key: &'static str,
    value: CheckoutValue,
}

impl CheckoutRow {
    fn new(label_key: &'static str, value: CheckoutValue) -> Self {
        Self { label_key, value }
    }

    fn format(&self, money: impl Fn(f64) -> String) -> String {
        match self.value {
            CheckoutValue::Count(count) => count.to_string(),
            CheckoutValue::Money(amount) => money(amount),
            CheckoutValue::Out(amount) => signed_money(-amount, &money),
            CheckoutValue::In(amount) => signed_money(amount, &money),
            CheckoutValue::Signed(amount) => signed_money(amount, &money),
        }
    }
}

/// Summary rows of a cashier/manager (or other cash-handling staff) checkout
/// before the drawer reconciliation, in print order, for every renderer.
///
/// Founder rule (13/10/2026): orders, sales and the opening float always
/// print; payment methods without payments and optional money lines at zero
/// (refunds, expenses, cash drops, driver cash, inherited returns, staff
/// payouts) are left out. A non-zero line is never dropped.
fn shift_net_collections_rows(doc: &ShiftCheckoutDoc) -> Vec<CheckoutRow> {
    let Some(collections) = doc.net_collections.as_ref() else {
        return Vec::new();
    };
    net_collections_rows(collections)
}

fn net_collections_rows(collections: &serde_json::Value) -> Vec<CheckoutRow> {
    let amount = |value: &serde_json::Value, key: &str, cents_key: &str| {
        value[cents_key]
            .as_i64()
            .map(|cents| cents as f64 / 100.0)
            .or_else(|| value[key].as_f64())
            .unwrap_or(0.0)
    };
    let mut rows = vec![CheckoutRow::new(
        "Net collections",
        CheckoutValue::Money(amount(collections, "total", "totalCents")),
    )];
    if let Some(tenders) = collections["tenders"].as_array() {
        for tender in tenders {
            // Takings per tender; refunds print once on their own line.
            let received = amount(tender, "received", "receivedCents");
            if !has_print_money(received) {
                continue;
            }
            let label = match tender["tender"].as_str() {
                Some("cash") => "Cash",
                Some("card") => "Card",
                Some("twint") => "TWINT",
                _ => "Other",
            };
            rows.push(CheckoutRow::new(label, CheckoutValue::Money(received)));
        }
    }
    let refunded = amount(collections, "refunded", "refundedCents");
    if has_print_money(refunded) {
        rows.push(CheckoutRow::new("Refunds", CheckoutValue::Out(refunded)));
    }
    let tips = amount(collections, "tips", "tipsCents");
    if has_print_money(tips) {
        rows.push(CheckoutRow::new(
            "of which tips",
            CheckoutValue::Money(tips),
        ));
    }
    rows
}

fn shift_checkout_summary_rows(doc: &ShiftCheckoutDoc) -> Vec<CheckoutRow> {
    use CheckoutValue::{Count, In, Money, Out};
    let mut rows = vec![CheckoutRow::new("Orders", Count(doc.orders_count))];
    if doc.net_collections.is_some() {
        rows.extend(shift_net_collections_rows(doc));
    } else {
        rows.push(CheckoutRow::new("Sales", Money(doc.sales_amount)));
    }
    fn push_money(rows: &mut Vec<CheckoutRow>, key: &'static str, value: CheckoutValue) {
        let amount = match value {
            CheckoutValue::Money(amount)
            | CheckoutValue::Out(amount)
            | CheckoutValue::In(amount)
            | CheckoutValue::Signed(amount) => amount,
            CheckoutValue::Count(count) => count as f64,
        };
        if has_print_money(amount) {
            rows.push(CheckoutRow::new(key, value));
        }
    }
    if should_render_shift_checkout_cashier_summary(doc) {
        push_money(&mut rows, "Cash Sales", Money(doc.cash_sales));
        push_money(&mut rows, "Card Sales", Money(doc.card_sales));
        rows.push(CheckoutRow::new("Opening", Money(doc.opening_amount)));
        if doc.net_collections.is_none() {
            push_money(&mut rows, "Refunds", Out(doc.cash_refunds));
        }
        push_money(&mut rows, "Expenses", Out(doc.total_expenses));
        push_money(&mut rows, "Cash Drops", Out(doc.cash_drops));
        push_money(&mut rows, "Driver Given", Out(doc.driver_cash_given));
        push_money(&mut rows, "Driver Returned", In(doc.driver_cash_returned));
    } else {
        push_money(&mut rows, "Expenses", Money(doc.total_expenses));
        if doc.net_collections.is_none() {
            push_money(&mut rows, "Refunds", Money(doc.cash_refunds));
        }
        rows.push(CheckoutRow::new("Opening", Money(doc.opening_amount)));
    }
    if doc.transferred_staff_count > 0 {
        rows.push(CheckoutRow::new(
            "Transferred Staff",
            Count(doc.transferred_staff_count),
        ));
        push_money(
            &mut rows,
            "Transferred Staff Returns",
            In(doc.transferred_staff_returns),
        );
    }
    if should_render_shift_checkout_cashier_summary(doc) {
        push_money(&mut rows, "Staff Payouts", Out(doc.staff_payouts_total));
    }
    rows
}

/// Expected, counted and variance of an ordinary (not gift-bound) checkout.
/// A value the checkout does not know is left out rather than printed as an
/// English "N/A"; the bold "Expected In Drawer" total follows separately.
fn shift_checkout_drawer_rows(doc: &ShiftCheckoutDoc) -> Vec<CheckoutRow> {
    let counted_key = if should_render_shift_checkout_cashier_summary(doc) {
        "Counted Cash"
    } else {
        "Closing"
    };
    [
        ("Expected", doc.expected_amount.map(CheckoutValue::Money)),
        (counted_key, doc.closing_amount.map(CheckoutValue::Money)),
        ("Variance", doc.variance_amount.map(CheckoutValue::Signed)),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| CheckoutRow::new(key, value)))
    .collect()
}

/// Tips received by a non-driver checkout, printed only when non-zero.
fn shift_checkout_tips_row(doc: &ShiftCheckoutDoc) -> Option<f64> {
    if should_render_shift_checkout_driver_summary(doc) || doc.net_collections.is_some() {
        return None;
    }
    Some(shift_checkout_tips_received(doc)).filter(|amount| has_print_money(*amount))
}

fn customization_qty(value: f64) -> String {
    if value <= 0.0 {
        return "1".to_string();
    }
    qty(value)
}

fn trim_to_option(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
}

fn build_primary_category_name(item: &ReceiptItem) -> Option<String> {
    if let Some(category) = trim_to_option(item.category_name.as_deref()) {
        return Some(category);
    }

    if let Some(path) = trim_to_option(item.category_path.as_deref()) {
        let primary = path
            .split('>')
            .next()
            .map(str::trim)
            .filter(|entry| !entry.is_empty());
        if let Some(primary) = primary {
            return Some(primary.to_string());
        }
        return Some(path);
    }

    trim_to_option(item.subcategory_name.as_deref())
}

fn category_line(_lang: &str, item: &ReceiptItem) -> Option<String> {
    build_primary_category_name(item)
}

fn push_unique_line(lines: &mut Vec<String>, raw: Option<&str>) {
    let Some(trimmed) = trim_to_option(raw) else {
        return;
    };
    if lines
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&trimmed))
    {
        return;
    }
    lines.push(trimmed);
}

fn disabled_flag(enabled: &bool) -> bool {
    !*enabled
}

fn order_note_lines(doc: &OrderReceiptDoc) -> Vec<String> {
    if doc.preserve_box_customer_notes {
        return doc.order_notes.clone();
    }
    let mut lines: Vec<String> = Vec::new();
    for raw in &doc.order_notes {
        push_unique_line(&mut lines, Some(raw.as_str()));
    }
    lines
}

fn is_box_platform_slip(doc: &OrderReceiptDoc) -> bool {
    doc.platform_slip
        .as_ref()
        .is_some_and(PlatformSlipInfo::is_box)
}

fn platform_comment(doc: &OrderReceiptDoc, lang: &str) -> Option<String> {
    let comment = platform_order_level_notes(doc, lang).join("\n");
    let first = comment.chars().next()?;
    if first.is_lowercase() {
        return Some(
            first
                .to_uppercase()
                .chain(comment[first.len_utf8()..].chars())
                .collect(),
        );
    }
    Some(comment)
}

/// Limit the customer text across all paragraphs, after wrapping at the
/// actual paper width. Reserve room on the final line for the cut marker.
fn capped_platform_comment_lines(
    comment: &str,
    width: usize,
    measure: impl Fn(&str) -> usize,
    ellipsis: &str,
) -> Vec<String> {
    const MAX_LINES: usize = 6;
    const MAX_CHARS: usize = 300;
    let prefix: String = comment.chars().take(MAX_CHARS + 1).collect();
    let wrap = |char_limit: usize| -> Vec<String> {
        let text: String = prefix
            .chars()
            .take(char_limit)
            .filter_map(|ch| match ch {
                '\n' => Some(ch),
                '\t' => Some(' '),
                _ if ch.is_control() => None,
                _ => Some(ch),
            })
            .collect();
        text.lines()
            .flat_map(|line| wrap_platform_comment_line(line, width, &measure))
            .take(MAX_LINES + 1)
            .map(str::to_owned)
            .collect()
    };
    let mut lines = wrap(MAX_CHARS);
    if prefix.chars().count() > MAX_CHARS || lines.len() > MAX_LINES {
        lines = wrap(MAX_CHARS - ellipsis.chars().count());
        lines.truncate(MAX_LINES);
        if let Some(line) = lines.last_mut() {
            line.truncate(line.trim_end().len());
            while !line.is_empty() && measure(&format!("{line}{ellipsis}")) > width {
                line.pop();
            }
            line.push_str(ellipsis);
        } else {
            lines.push(ellipsis.to_owned());
        }
    }
    lines
}

fn reserve_raster_comment_height(image: &mut GrayImage, extra_height: i32) {
    let width = image.width();
    let height = image.height() + extra_height as u32;
    let mut pixels = std::mem::replace(image, GrayImage::new(0, 0)).into_raw();
    pixels.resize((width * height) as usize, 255);
    *image = GrayImage::from_raw(width, height, pixels).expect("sized receipt canvas");
}

fn platform_remaining_order_notes<'a>(doc: &'a OrderReceiptDoc, lang: &str) -> Vec<&'a str> {
    let Some(info) = &doc.platform_slip else {
        return doc
            .order_notes
            .iter()
            .skip(doc.platform_comment_note_count.unwrap_or_default())
            .map(String::as_str)
            .collect();
    };
    if let Some(count) = info.platform_customer_note_count {
        doc.order_notes
            .iter()
            .skip(count)
            .map(String::as_str)
            .collect()
    } else if info.is_box() {
        Vec::new()
    } else {
        doc.order_notes
            .iter()
            .map(String::as_str)
            .filter(|note| is_platform_order_code_note(doc, note.trim(), lang))
            .collect()
    }
}

fn order_notes_after_platform_comment(doc: &OrderReceiptDoc, lang: &str) -> Vec<String> {
    if doc.platform_slip.is_none() && doc.platform_comment_note_count.is_none() {
        return order_note_lines(doc);
    }
    let mut notes = Vec::new();
    for note in platform_remaining_order_notes(doc, lang) {
        if doc.preserve_box_customer_notes {
            notes.push(note.to_owned());
        } else {
            push_unique_line(&mut notes, Some(note));
        }
    }
    notes
}

fn append_platform_comment_html(
    body: &mut String,
    doc: &OrderReceiptDoc,
    lang: &str,
    width: usize,
) {
    if let Some(comment) = platform_comment(doc, lang) {
        // The HTML preview has a fixed content width. Use fixed-width cells
        // so the browser preserves the same number of lines as the cap.
        let comment = capped_platform_comment_lines(
            &comment,
            width.min(42),
            |text| text.chars().count(),
            "…",
        )
        .join("\n");
        body.push_str(&format!(
            "<div class=\"note\" style=\"white-space:pre;font-family:monospace\"><strong>{}<br>{}</strong></div>",
            esc(receipt_label(lang, "Comments:")),
            esc(&comment)
        ));
    }
}

fn html_order_total_money(
    doc: &OrderReceiptDoc,
    cfg: &LayoutConfig,
    amount: f64,
    currency: &str,
) -> String {
    if doc.totals.iter().any(|total| total.label == "Driver tip") {
        money_with_currency_locale(amount, currency, cfg.decimal_comma)
    } else {
        money_with_currency(amount, currency)
    }
}

/// Founder 07/09/2026: on the kiosk slip the order-level note leads with `***`
/// and carries no underline markers. The `_..._` form was reaching the paper as
/// literal underscores — «_Σημείωση: Θα περάσω σε 15'_» — because this text is
/// drawn, not marked up. Every other slip keeps the labelled, underlined form.
fn kiosk_order_note_display(lang: &str, note: &str) -> String {
    format!("***{}: {note}", receipt_label(lang, "Note"))
}

fn kitchen_order_note_lines(doc: &KitchenTicketDoc) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    push_unique_line(&mut lines, doc.delivery_notes.as_deref());
    push_unique_line(&mut lines, doc.special_instructions.as_deref());
    lines
}

/// Founder 07/09/2026: on the kiosk slip the ingredients should read a notch
/// under the category and sit a little further right, so the eye separates
/// «what was ordered» from «how it was made». 0.88 of the item text keeps them
/// legible on 58 mm paper while staying visibly smaller.
fn ingredient_raster_style(base: RasterTextStyle) -> RasterTextStyle {
    RasterTextStyle {
        size_px: base.size_px * 0.88,
        line_height: ((base.line_height as f32) * 0.9).round() as i32,
        ..base
    }
}

/// The extra indent that goes with it. Non-kiosk slips keep their two spaces.
fn ingredient_indent(kiosk_slip: bool) -> &'static str {
    if kiosk_slip {
        "     "
    } else {
        "  "
    }
}

fn category_raster_style(base: RasterTextStyle) -> RasterTextStyle {
    RasterTextStyle {
        weight: RasterTextWeight::Bold,
        ..base
    }
}

fn format_discount_percent(percent: f64) -> String {
    let clamped = if percent.is_finite() {
        percent.max(0.0)
    } else {
        0.0
    };
    if (clamped.fract()).abs() < f64::EPSILON {
        format!("{}%", clamped as i64)
    } else {
        let raw = format!("{clamped:.2}");
        let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
        format!("{trimmed}%")
    }
}

fn total_label_text(lang: &str, total: &TotalsLine) -> String {
    let base = receipt_label(lang, &total.label);
    if total.label.eq_ignore_ascii_case("discount") {
        if let Some(percent) = total.discount_percent.filter(|value| *value > 0.0) {
            return format!("{base} ({})", format_discount_percent(percent));
        }
    }
    base.to_string()
}

/// Founder rule 07/09/2026: a note attached to an ITEM prints inside braces on
/// the kiosk customer receipt — «{Ξεροψημένη}» — with no «Σημείωση:» label and
/// no underline. Every other slip keeps the labelled form it has always had.
fn item_note_display(lang: &str, note: &str, kiosk_slip: bool) -> String {
    if kiosk_slip {
        format!("{{{note}}}")
    } else {
        format!("{}: {note}", receipt_label(lang, "Note"))
    }
}

fn customization_display(
    lang: &str,
    customization: &ReceiptCustomizationLine,
    include_price: bool,
) -> String {
    let mut line = customization.name.trim().to_string();
    let quantity = customization_qty(customization.quantity);
    if quantity != "1" {
        line.push_str(&format!(" x{quantity}"));
    }
    if customization.is_little {
        line.push_str(&format!(" ({})", receipt_label(lang, "Little")));
    }
    if include_price {
        if let Some(price) = customization.price.filter(|value| *value > 0.0) {
            line.push_str(&format!(" (+{})", money(price)));
        }
    }
    line
}

fn split_customizations(
    item: &ReceiptItem,
) -> (
    Vec<&ReceiptCustomizationLine>,
    Vec<&ReceiptCustomizationLine>,
) {
    let mut with_items = Vec::new();
    let mut without_items = Vec::new();
    for customization in &item.customizations {
        // Junk feed entries (efood sandbox ships a material literally named
        // ",") must carry at least one letter or digit to print.
        if !customization.name.trim().chars().any(char::is_alphanumeric) {
            continue;
        }
        if customization.is_without {
            without_items.push(customization);
        } else {
            with_items.push(customization);
        }
    }
    (with_items, without_items)
}

fn append_customizations_html(
    body: &mut String,
    item: &ReceiptItem,
    lang: &str,
    show_prices: bool,
) {
    let (with_items, without_items) = split_customizations(item);
    if with_items.is_empty() && without_items.is_empty() {
        return;
    }

    if !with_items.is_empty() {
        for customization in with_items {
            body.push_str(&format!(
                "<div class=\"note\">+ {}</div>",
                esc(&customization_display(lang, customization, show_prices))
            ));
        }
    }

    if !without_items.is_empty() {
        body.push_str(&format!(
            "<div class=\"note\">- {}</div>",
            esc(receipt_label(lang, "Without"))
        ));
        for customization in without_items {
            body.push_str(&format!(
                "<div class=\"note\">&nbsp;&nbsp;- {}</div>",
                esc(&customization_display(lang, customization, false))
            ));
        }
    }
}

fn delivery_value_or_dash(value: Option<&str>) -> String {
    value
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| "-".to_string())
}

fn extract_postal_from_text(input: &str) -> Option<String> {
    let mut digit_tokens: Vec<String> = Vec::new();
    for token in input.split(|ch: char| !ch.is_ascii_digit()) {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            digit_tokens.push(trimmed.to_string());
        }
    }
    for (idx, token) in digit_tokens.iter().enumerate() {
        if token.len() == 5 {
            return Some(token.clone());
        }
        if token.len() == 3 {
            if let Some(next) = digit_tokens.get(idx + 1) {
                if next.len() == 2 {
                    return Some(format!("{token}{next}"));
                }
            }
        }
    }
    None
}

fn extract_floor_from_text(input: &str) -> Option<String> {
    let normalized = input.trim().to_ascii_lowercase();
    if !(normalized.contains("floor") || normalized.contains("όρο") || normalized.contains("οροφ"))
    {
        return None;
    }
    let digits: String = input.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn extract_city_from_text(input: &str) -> Option<String> {
    let normalized = input.trim().to_ascii_lowercase();
    if normalized.contains("floor") || normalized.contains("όρο") || normalized.contains("οροφ")
    {
        return None;
    }

    let mut cleaned = String::new();
    for ch in input.chars() {
        if ch.is_ascii_digit() {
            continue;
        }
        if matches!(ch, ',' | ';' | ':' | '|' | '-' | '_') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<&str>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn normalize_delivery_address_components(
    doc: &OrderReceiptDoc,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let mut address = trim_to_option(doc.delivery_address.as_deref());
    let mut city = trim_to_option(doc.delivery_city.as_deref());
    let mut postal = trim_to_option(doc.delivery_postal_code.as_deref());
    let mut floor = trim_to_option(doc.delivery_floor.as_deref());

    if let Some(address_text) = address.as_deref() {
        let segments = split_address_segments(address_text);
        if let Some(first) = segments.first() {
            // Lock: the Address line is always the first street segment only.
            address = Some(first.clone());
        }
        for segment in segments.iter().skip(1) {
            if city.is_none() {
                city = extract_city_from_text(segment);
            }
            if postal.is_none() {
                postal = extract_postal_from_text(segment);
            }
            if floor.is_none() {
                floor = extract_floor_from_text(segment);
            }
        }
    }

    (address, city, postal, floor)
}

/// Collect delivery fields as (label, value) pairs for HTML rendering.
fn delivery_fields<'a>(doc: &'a OrderReceiptDoc, lang: &str) -> Vec<(&'a str, &'a str)> {
    let mut fields: Vec<(&str, &str)> = Vec::new();
    let try_field = |opt: &'a Option<String>| -> Option<&'a str> {
        opt.as_deref().map(str::trim).filter(|v| !v.is_empty())
    };
    if let Some(v) = try_field(&doc.driver_name) {
        fields.push((receipt_label(lang, "Driver"), v));
    }
    if let Some(v) = try_field(&doc.delivery_address) {
        fields.push((receipt_label(lang, "Address"), v));
    }
    if let Some(v) = try_field(&doc.customer_phone) {
        fields.push((receipt_label(lang, "Phone"), v));
    }
    if let Some(v) = try_field(&doc.delivery_city) {
        fields.push((receipt_label(lang, "City"), v));
    }
    if let Some(v) = try_field(&doc.delivery_postal_code) {
        fields.push((receipt_label(lang, "Postal Code"), v));
    }
    if let Some(v) = try_field(&doc.delivery_floor) {
        fields.push((receipt_label(lang, "Floor"), v));
    }
    if let Some(v) = try_field(&doc.name_on_ringer) {
        fields.push((receipt_label(lang, "Name on ringer"), v));
    }
    fields
}

/// Founder 07/09/2026: the kiosk customer receipt opens with the CUSTOMER's
/// own details — name and phone — and, when the order is a delivery, the full
/// address. It used to open with «Kiosk context: …» / «Kiosk source: … -> …»,
/// which is routing bookkeeping the customer has no use for (those still ride
/// on the kitchen ticket, where they say which kiosk sent the order).
///
/// Returns an empty vec for every non-kiosk slip, so nothing else changes.
fn kiosk_customer_block_lines<'a>(doc: &'a OrderReceiptDoc, lang: &str) -> Vec<(&'a str, &'a str)> {
    if !doc.kiosk_slip {
        return Vec::new();
    }

    let field = |opt: &'a Option<String>| -> Option<&'a str> {
        opt.as_deref().map(str::trim).filter(|v| !v.is_empty())
    };

    let mut lines: Vec<(&str, &str)> = Vec::new();
    if let Some(v) = field(&doc.customer_name) {
        lines.push((receipt_label(lang, "Customer"), v));
    }
    if let Some(v) = field(&doc.customer_phone) {
        lines.push((receipt_label(lang, "Phone"), v));
    }

    // Delivery needs the whole address, not just a contact.
    if doc.order_type.trim().eq_ignore_ascii_case("delivery") {
        if let Some(v) = field(&doc.delivery_address) {
            lines.push((receipt_label(lang, "Address"), v));
        }
        if let Some(v) = field(&doc.delivery_city) {
            lines.push((receipt_label(lang, "City"), v));
        }
        if let Some(v) = field(&doc.delivery_postal_code) {
            lines.push((receipt_label(lang, "Postal Code"), v));
        }
        if let Some(v) = field(&doc.delivery_floor) {
            lines.push((receipt_label(lang, "Floor"), v));
        }
        if let Some(v) = field(&doc.name_on_ringer) {
            lines.push((receipt_label(lang, "Name on ringer"), v));
        }
    }

    lines
}

/// Founder 07/09/2026: a kiosk DELIVERY slip printed the address twice — once in
/// the customer block and again under a «ΠΑΡΑΔΟΣΗ» heading, which also repeated
/// the order type the meta line already states. Whatever the customer block
/// carried, it carried the whole address, so the second section is pure
/// repetition and is dropped.
///
/// Deliberately keyed off the block ACTUALLY being non-empty rather than off
/// `kiosk_slip` alone: an order with neither contact nor address prints no
/// customer block, and suppressing the delivery section there would lose the
/// address altogether. False for every non-kiosk slip.
fn kiosk_block_covers_delivery(doc: &OrderReceiptDoc, lang: &str) -> bool {
    doc.order_type.trim().eq_ignore_ascii_case("delivery")
        && !kiosk_customer_block_lines(doc, lang).is_empty()
}

/// Saved customer name/phone for any non-delivery, non-kiosk slip (pickup,
/// dine-in, takeaway). Delivery and kiosk slips already carry the contact
/// through their own blocks, so callers only consult this once those are
/// confirmed empty. Returns an empty vec when no contact is saved so no
/// customer block prints at all.
fn pickup_customer_block_lines<'a>(
    doc: &'a OrderReceiptDoc,
    lang: &str,
) -> Vec<(&'a str, &'a str)> {
    let field = |opt: &'a Option<String>| -> Option<&'a str> {
        opt.as_deref().map(str::trim).filter(|v| !v.is_empty())
    };
    let mut lines: Vec<(&str, &str)> = Vec::new();
    if let Some(v) = field(&doc.customer_name) {
        lines.push((receipt_label(lang, "Customer"), v));
    }
    if let Some(v) = field(&doc.customer_phone) {
        lines.push((receipt_label(lang, "Phone"), v));
    }
    lines
}

fn delivery_slip_info_lines(doc: &OrderReceiptDoc, lang: &str) -> Vec<(String, String)> {
    if uses_wolt_contact_fields(doc) {
        return platform_delivery_lines(doc, lang);
    }
    let (address, city, postal, floor) = normalize_delivery_address_components(doc);
    vec![
        (
            receipt_label(lang, "Driver").to_string(),
            delivery_value_or_dash(doc.driver_name.as_deref()),
        ),
        (
            receipt_label(lang, "Customer").to_string(),
            delivery_value_or_dash(doc.customer_name.as_deref()),
        ),
        (
            receipt_label(lang, "Phone").to_string(),
            delivery_value_or_dash(doc.customer_phone.as_deref()),
        ),
        (
            receipt_label(lang, "Address").to_string(),
            delivery_value_or_dash(address.as_deref()),
        ),
        (
            receipt_label(lang, "City").to_string(),
            delivery_value_or_dash(city.as_deref()),
        ),
        (
            receipt_label(lang, "Postal").to_string(),
            delivery_value_or_dash(postal.as_deref()),
        ),
        (
            receipt_label(lang, "Floor").to_string(),
            delivery_value_or_dash(floor.as_deref()),
        ),
        (
            receipt_label(lang, "Ringer").to_string(),
            delivery_value_or_dash(doc.name_on_ringer.as_deref()),
        ),
    ]
}

fn is_change_like_payment_label(label: &str) -> bool {
    let normalized = label.trim().to_lowercase();
    normalized == "change" || normalized == "received" || normalized == "ρέστα"
}

fn payment_amount_unknown(payment: &PaymentLine) -> bool {
    payment
        .detail
        .as_deref()
        .map(str::trim)
        .is_some_and(|detail| detail.eq_ignore_ascii_case(PAYMENT_DETAIL_AMOUNT_UNKNOWN))
}

fn method_only_payment_label(doc: &OrderReceiptDoc, lang: &str) -> Option<String> {
    doc.payments.iter().find_map(|payment| {
        if is_change_like_payment_label(&payment.label) {
            return None;
        }
        if !payment_amount_unknown(payment) {
            return None;
        }
        let mapped = receipt_label(lang, &payment.label).trim();
        if mapped.is_empty() {
            None
        } else {
            Some(mapped.to_string())
        }
    })
}

fn has_payment_amount_warning(doc: &OrderReceiptDoc) -> bool {
    doc.payments.iter().any(|payment| {
        !is_change_like_payment_label(&payment.label) && payment_amount_unknown(payment)
    })
}

/// Render item customizations using the new `item-mods` class.
fn append_customizations_html_v2(
    body: &mut String,
    item: &ReceiptItem,
    lang: &str,
    show_prices: bool,
) {
    let (with_items, without_items) = split_customizations(item);
    if with_items.is_empty() && without_items.is_empty() {
        return;
    }
    let mut mods = Vec::new();
    for customization in with_items {
        mods.push(format!(
            "+ {}",
            esc(&customization_display(lang, customization, show_prices))
        ));
    }
    if !without_items.is_empty() {
        for customization in without_items {
            mods.push(format!(
                "- {} {}",
                esc(receipt_label(lang, "Without")),
                esc(&customization_display(lang, customization, false))
            ));
        }
    }
    if !mods.is_empty() {
        body.push_str(&format!(
            "<div class=\"item-mods\">{}</div>",
            mods.join("<br>")
        ));
    }
}

fn should_render_delivery_block(doc: &OrderReceiptDoc) -> bool {
    if !doc.order_type.trim().eq_ignore_ascii_case("delivery") {
        return false;
    }

    [
        doc.driver_name.as_deref(),
        doc.delivery_address.as_deref(),
        doc.customer_phone.as_deref(),
        doc.delivery_city.as_deref(),
        doc.delivery_postal_code.as_deref(),
        doc.delivery_floor.as_deref(),
        doc.name_on_ringer.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .any(|value| !value.is_empty())
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    let width = width.max(8);

    for token in text.split_whitespace() {
        let token_len = token.chars().count();
        if token_len > width {
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }

            let chars: Vec<char> = token.chars().collect();
            let mut chunks = chars.chunks(width).peekable();
            while let Some(chunk) = chunks.next() {
                let chunk: String = chunk.iter().collect();
                if chunks.peek().is_some() {
                    out.push(chunk);
                } else {
                    line = chunk;
                }
            }
            continue;
        }

        if line.is_empty() {
            line.push_str(token);
            continue;
        }
        let next_len = line.chars().count() + 1 + token.chars().count();
        if next_len > width {
            out.push(line);
            line = token.to_string();
        } else {
            line.push(' ');
            line.push_str(token);
        }
    }
    if !line.is_empty() {
        out.push(line);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn split_token_pixels<F>(token: &str, indent: &str, max_width: i32, measure: &F) -> Vec<String>
where
    F: Fn(&str) -> i32,
{
    let mut chunks = Vec::new();
    let mut current = indent.to_string();

    for ch in token.chars() {
        let mut candidate = current.clone();
        candidate.push(ch);
        if measure(&candidate) > max_width && current != indent {
            chunks.push(current);
            current = indent.to_string();
            current.push(ch);
        } else {
            current = candidate;
        }
    }

    if current != indent {
        chunks.push(current);
    }
    chunks
}

fn apply_character_set(
    builder: &mut EscPosBuilder,
    character_set: &str,
    greek_render_mode: Option<&str>,
    escpos_code_page: Option<u8>,
    use_star_commands: bool,
) -> Vec<RenderWarning> {
    let mut warnings = Vec::new();
    let cs = character_set.trim().to_ascii_uppercase();

    // When user provides an explicit code page override, use it directly.
    // This lets users match the exact code page number for their printer model
    // (e.g. CP737 = 14 on Epson TM-T88III, 15 on Star mcPrint, 17 on some others).
    let is_greek = matches!(
        cs.as_str(),
        "PC737_GREEK" | "CP66_GREEK" | "PC851_GREEK" | "PC869_GREEK" | "PC1253_GREEK"
    );

    // Helper: select the right code page command for the printer brand.
    // Star Line Mode uses ESC GS t n (0x1B 0x1D 0x74 n), whereas
    // standard ESC/POS uses ESC t n (0x1B 0x74 n).
    let set_code_page = |b: &mut EscPosBuilder, page: u8| {
        if use_star_commands {
            b.star_code_page(page);
        } else {
            b.code_page(page);
        }
    };

    if let Some(page) = escpos_code_page {
        if is_greek {
            set_code_page(builder, page);
            builder.set_greek_mode(true);
        } else {
            set_code_page(builder, page);
        }
    } else {
        // Default code page numbers (standard Epson ESC/POS)
        match cs.as_str() {
            "PC437_USA" => {
                set_code_page(builder, 0);
            }
            "PC850_MULTILINGUAL" => {
                set_code_page(builder, 2);
            }
            "PC852_LATIN2" => {
                set_code_page(builder, 18);
            }
            "PC866_CYRILLIC" => {
                set_code_page(builder, 17);
            }
            "PC1252_LATIN1" => {
                set_code_page(builder, 16);
            }
            "PC737_GREEK" | "CP66_GREEK" | "PC851_GREEK" | "PC869_GREEK" | "PC1253_GREEK" => {
                if use_star_commands {
                    builder.star_code_page(15);
                } else {
                    builder.code_page(14);
                }
                builder.set_greek_mode(true);
            }
            _ => {
                set_code_page(builder, 0);
                warnings.push(RenderWarning {
                    code: "character_set_fallback".to_string(),
                    message: format!("Unsupported character set {cs}. Using PC437 fallback"),
                });
            }
        };
    }

    if greek_render_mode
        .map(|v| v.trim().eq_ignore_ascii_case("bitmap"))
        .unwrap_or(false)
    {
        warnings.push(RenderWarning {
            code: "greek_bitmap_fallback".to_string(),
            message: "Greek bitmap mode is not available; using text mode".to_string(),
        });
    }
    warnings
}

/// Public wrapper for `apply_character_set` used by the Greek test print command.
pub fn apply_character_set_for_test(
    builder: &mut EscPosBuilder,
    character_set: &str,
    greek_render_mode: Option<&str>,
    escpos_code_page: Option<u8>,
    brand: crate::printers::PrinterBrand,
    emulation_mode: ReceiptEmulationMode,
) -> Vec<RenderWarning> {
    apply_character_set(
        builder,
        character_set,
        greek_render_mode,
        escpos_code_page,
        uses_star_commands(brand, emulation_mode),
    )
}

// ---------------------------------------------------------------------------
// Auto-configuration helpers
// ---------------------------------------------------------------------------

/// Map app language code to the appropriate ESC/POS character set.
///
/// Used for plug-and-play auto-configuration: when the user hasn't manually
/// set a character set and the app language is non-English, this provides
/// the best default character set for that language.
pub fn language_to_character_set(language: &str) -> &'static str {
    match language.trim().to_ascii_lowercase().as_str() {
        // Albanian rides on the Greek code page on purpose. Its own letters
        // (`ë`, `ç`) are folded to ASCII on the text path whatever the code
        // page, so nothing is lost — while an Albanian-speaking cashier in a
        // Greek shop keeps Greek product and customer names printing correctly
        // instead of turning into `?` the moment the UI language changes.
        "el" | "sq" => "PC737_GREEK",
        "de" | "fr" | "it" | "es" | "pt" | "nl" => "PC850_MULTILINGUAL",
        "ru" | "uk" | "bg" => "PC866_CYRILLIC",
        "pl" | "cs" | "sk" | "hr" | "hu" | "ro" => "PC852_LATIN2",
        _ => "PC437_USA",
    }
}

/// Resolve the ESC/POS code page number for a (brand, character_set) pair.
///
/// Different printer brands assign different numbers to the same code page
/// encoding. This lookup table is derived from the escpos-printer-db project
/// and official programming manuals.
///
/// Returns `None` if the combination is unknown.
pub fn resolve_auto_code_page(
    brand: crate::printers::PrinterBrand,
    character_set: &str,
) -> Option<u8> {
    use crate::printers::PrinterBrand::*;
    let cs = character_set.trim().to_ascii_uppercase();

    match cs.as_str() {
        "PC437_USA" => Some(match brand {
            Star => 1,
            _ => 0,
        }),
        "PC737_GREEK" => Some(match brand {
            Star => 15,
            _ => 14,
        }),
        "PC850_MULTILINGUAL" => Some(match brand {
            Star => 4,
            _ => 2,
        }),
        "PC852_LATIN2" => Some(match brand {
            Star => 5,
            _ => 18,
        }),
        "PC866_CYRILLIC" => Some(match brand {
            Star => 10,
            _ => 17,
        }),
        "PC1252_LATIN1" => Some(match brand {
            Star => 32,
            _ => 16,
        }),
        "PC851_GREEK" => Some(match brand {
            Star => 15, // Star maps both CP737 and CP851 to page 15
            _ => 11,
        }),
        "PC869_GREEK" => Some(match brand {
            Star => 17,
            _ => 15,
        }),
        "PC1253_GREEK" | "CP66_GREEK" => None, // non-standard; use profile override
        _ => None,
    }
}

fn html_shell(title: &str, body: &str, cfg: &LayoutConfig) -> String {
    let template_cls = match cfg.template {
        ReceiptTemplate::Modern => "modern",
        ReceiptTemplate::Classic => "classic",
    };
    // Scale classic CSS font sizes: base_size * text_scale (base sizes are the
    // original unscaled values; at text_scale=1.0 they match the original CSS).
    let ts = cfg.text_scale;
    let classic_font_scale = match cfg.font_type {
        FontType::A => 1.0_f32,
        FontType::B => 0.88_f32,
    };
    let classic_spacing_scale = match cfg.layout_density {
        LayoutDensity::Compact => 0.9_f32,
        LayoutDensity::Balanced => 1.0_f32,
        LayoutDensity::Spacious => 1.18_f32,
    } * cfg.layout_density_scale.clamp(0.7, 1.35);
    let classic_meta_line_height = match cfg.layout_density {
        LayoutDensity::Compact => 1.65_f32,
        LayoutDensity::Balanced => 1.85_f32,
        LayoutDensity::Spacious => 2.05_f32,
    } * cfg.layout_density_scale.clamp(0.7, 1.35);
    let classic_detail_line_height = match cfg.layout_density {
        LayoutDensity::Compact => 1.55_f32,
        LayoutDensity::Balanced => 1.75_f32,
        LayoutDensity::Spacious => 1.95_f32,
    } * cfg.layout_density_scale.clamp(0.7, 1.35);
    let classic_footer_line_height = match cfg.layout_density {
        LayoutDensity::Compact => 1.7_f32,
        LayoutDensity::Balanced => 2.0_f32,
        LayoutDensity::Spacious => 2.2_f32,
    } * cfg.layout_density_scale.clamp(0.7, 1.35);
    let classic_header_weight = if cfg.header_emphasis == HeaderEmphasis::Strong {
        700
    } else {
        500
    };
    let classic_header_letter_spacing = if cfg.header_emphasis == HeaderEmphasis::Strong {
        3.0_f32
    } else {
        1.5_f32
    };
    let classic_section_padding_y = if cfg.header_emphasis == HeaderEmphasis::Strong {
        3.0_f32
    } else {
        2.0_f32
    };
    let classic_rule_margin = (10.0_f32 * classic_spacing_scale).round();
    let classic_section_margin_top = (10.0_f32 * classic_spacing_scale).round();
    let classic_section_margin_bottom = (8.0_f32 * classic_spacing_scale).round();
    let classic_item_margin_bottom = (6.0_f32 * classic_spacing_scale).round();
    let classic_item_mods_margin_top = classic_spacing_scale.max(1.0_f32);
    let classic_table_cell_padding = (2.0_f32 * classic_spacing_scale).round();
    let classic_footer_margin_top = (14.0_f32 * classic_spacing_scale).round();
    let c_store_name = 12.0_f32 * ts * classic_font_scale;
    let c_store_sub = 10.0_f32 * ts;
    let c_store_detail = 9.0_f32 * ts * classic_font_scale;
    let c_meta = 9.0_f32 * ts * classic_font_scale;
    let c_sec_head = 9.0_f32 * ts * classic_font_scale;
    let c_item = 10.0_f32 * ts * classic_font_scale;
    let c_item_mods = 8.5_f32 * ts * classic_font_scale;
    let c_table = 10.0_f32 * ts * classic_font_scale;
    let c_grand = 13.0_f32 * ts * classic_font_scale;
    let c_footer = 9.0_f32 * ts * classic_font_scale;
    // Logo dimensions scale with logo_scale (base: 60px circle, 11px text).
    let logo_w = (60.0_f32 * cfg.logo_scale).round();
    let logo_h = logo_w;
    let logo_font = (11.0_f32 * cfg.logo_scale).round();
    let body_font_weight = cfg.body_font_weight;
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1.0"/>
<title>{title}</title>
<link href="https://fonts.googleapis.com/css2?family=Playfair+Display:ital,wght@0,400;0,700;1,400;1,700&amp;family=Courier+Prime:wght@400;700&amp;family=IBM+Plex+Mono:wght@400;500;700&amp;display=swap" rel="stylesheet"/>
<style>
*, *::before, *::after {{ box-sizing: border-box; margin: 0; padding: 0; }}
body {{ background: #2a2a2a; display: flex; justify-content: center; padding: 32px 16px; min-height: 100vh; }}
.receipt {{ background: #fff; width: 300px; padding: 28px 22px 24px; box-shadow: 0 8px 40px rgba(0,0,0,0.5); color: #000; position: relative; }}
.receipt {{ font-weight: {body_font_weight}; }}
.receipt::before, .receipt::after {{ content: ''; position: absolute; left: 0; right: 0; height: 8px; background: repeating-linear-gradient(90deg, #fff 0 8px, transparent 8px 16px); }}
.receipt::before {{ top: -8px; }}
.receipt::after {{ bottom: -8px; }}

/* Logo */
.logo-area {{ text-align: center; margin-bottom: 12px; }}
.logo-circle {{ width: {logo_w}px; height: {logo_h}px; border: 2px solid #000; border-radius: 50%; margin: 0 auto 8px; display: flex; align-items: center; justify-content: center; overflow: hidden; }}
.logo-circle img {{ width: 100%; height: 100%; object-fit: contain; }}
.logo-circle .logo-text {{ font-size: {logo_font}px; font-weight: 700; text-transform: uppercase; text-align: center; line-height: 1.2; }}

/* Branch info (shared) */
.branch-info {{ text-align: center; margin-bottom: 14px; }}

/* ── MODERN ── */
.modern .branch-info .store-name {{ font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 11px; font-weight: 700; letter-spacing: 1.5px; text-transform: uppercase; margin-bottom: 1px; }}
.modern .branch-info .store-sub {{ font-family: 'Playfair Display', Georgia, serif; font-size: 10px; font-style: italic; color: #555; margin-bottom: 5px; }}
.modern .branch-info .store-detail {{ font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 8.5px; color: #555; line-height: 1.75; }}
.modern hr {{ border: none; border-top: 1px solid #000; margin: 12px 0; }}
.modern hr.thin {{ border-top: 1px dotted #bbb; margin: 10px 0; }}
.modern .order-type {{ font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 9px; font-weight: 700; letter-spacing: 2px; border: 1.5px solid #000; display: inline-block; padding: 2px 10px; text-align: center; margin-bottom: 8px; }}
.modern .meta-grid {{ display: grid; grid-template-columns: auto 1fr; column-gap: 10px; row-gap: 2px; font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 9px; }}
.modern .meta-grid .k {{ color: #888; }}
.modern .meta-grid .v {{ text-align: right; font-weight: 500; }}
.modern .sec-head {{ font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 9px; font-weight: 700; letter-spacing: 3px; text-transform: uppercase; text-align: center; margin-bottom: 10px; }}
.modern .item {{ font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 10px; margin-bottom: 8px; }}
.modern .item-row {{ display: flex; justify-content: space-between; }}
.modern .item-name {{ font-weight: 500; }}
.modern .item-price {{ font-weight: 700; }}
.modern .item-mods {{ font-size: 8.5px; color: #777; padding-left: 12px; margin-top: 2px; line-height: 1.6; }}
.modern table {{ width: 100%; font-family: 'IBM Plex Mono', ui-monospace, monospace; font-size: 10px; border-collapse: collapse; }}
.modern table td {{ padding: 2px 0; }}
.modern table .r {{ text-align: right; }}
.modern table .dim {{ color: #777; }}
.modern .grand td {{ font-size: 13px; font-weight: 700; padding-top: 6px; }}
.modern .change td {{ font-size: 13px; font-weight: 700; padding-top: 6px; }}
.modern .footer {{ text-align: center; margin-top: 14px; font-family: 'Playfair Display', Georgia, serif; font-size: 11px; font-style: italic; color: #555; }}

/* ── CLASSIC ── */
.classic {{ font-family: 'Courier Prime', 'Courier New', monospace; }}
.classic .branch-info .store-name {{ font-family: 'Courier Prime', 'Courier New', monospace; font-size: {c_store_name}px; font-weight: 700; letter-spacing: 1px; text-transform: uppercase; margin-bottom: 1px; }}
.classic .branch-info .store-sub {{ font-family: 'Playfair Display', Georgia, serif; font-size: {c_store_sub}px; font-style: italic; color: #555; margin-bottom: 5px; }}
.classic .branch-info .store-detail {{ font-family: 'Courier Prime', 'Courier New', monospace; font-size: {c_store_detail}px; color: #444; line-height: {classic_detail_line_height}; }}
.classic hr {{ border: none; border-top: 1px dashed #999; margin: {classic_rule_margin}px 0; }}
.classic hr.solid {{ border-top: 1px solid #000; margin: {classic_rule_margin}px 0; }}
.classic hr.double {{ border-top: 3px double #000; margin: {classic_rule_margin}px 0; }}
.classic .meta-line {{ font-size: {c_meta}px; line-height: {classic_meta_line_height}; }}
.classic .meta-line b {{ font-weight: 700; }}
.classic .sec-head {{ background: #000; color: #fff; font-family: 'Courier Prime', 'Courier New', monospace; font-size: {c_sec_head}px; font-weight: {classic_header_weight}; letter-spacing: {classic_header_letter_spacing}px; text-align: center; padding: {classic_section_padding_y}px 0; margin: {classic_section_margin_top}px 0 {classic_section_margin_bottom}px; }}
.classic .item {{ font-size: {c_item}px; margin-bottom: {classic_item_margin_bottom}px; }}
.classic .item-row {{ display: flex; justify-content: space-between; }}
.classic .item-name {{ font-weight: 700; }}
.classic .item-price {{ font-weight: 700; }}
.classic .item-mods {{ font-size: {c_item_mods}px; color: #666; padding-left: 10px; margin-top: {classic_item_mods_margin_top}px; line-height: {classic_detail_line_height}; }}
.classic table {{ width: 100%; font-family: 'Courier Prime', 'Courier New', monospace; font-size: {c_table}px; border-collapse: collapse; }}
.classic table td {{ padding: {classic_table_cell_padding}px 0; }}
.classic table .r {{ text-align: right; }}
.classic table .dim {{ color: #555; }}
.classic .grand td {{ font-size: {c_grand}px; font-weight: 700; padding-top: 5px; }}
.classic .change td {{ font-size: {c_grand}px; font-weight: 700; padding-top: 5px; }}
.classic .footer {{ text-align: center; margin-top: {classic_footer_margin_top}px; font-family: 'Courier Prime', 'Courier New', monospace; font-size: {c_footer}px; color: #666; line-height: {classic_footer_line_height}; letter-spacing: 1px; }}

/* Legacy compat classes */
.line {{ display: flex; justify-content: space-between; align-items: flex-start; gap: 8px; font-size: 10px; }}
.line > span {{ min-width: 0; overflow-wrap: anywhere; }}
.line > span:last-child {{ text-align: right; }}
.line strong {{ font-size: 11px; }}
.payment-value {{ display: inline-flex; align-items: center; justify-content: flex-end; gap: 3px; white-space: nowrap; }}
.payment-icon {{ width: 14px; height: 14px; flex: 0 0 14px; }}
.section {{ margin-top: 8px; border-top: 1px dashed #999; padding-top: 6px; }}
.note {{ color: #666; font-size: 9px; }}
.center {{ text-align: center; }}

/* Status banner (completed / canceled receipts) */
.status-banner {{ text-align: center; padding: 6px 0; margin-bottom: 10px; font-weight: 700; font-size: 13px; letter-spacing: 1px; border-radius: 4px; }}
.status-banner.completed {{ background: #e6f4ea; color: #1a7a34; border: 1px solid #a8d5b5; }}
.status-banner.canceled {{ background: #fce8e8; color: #b00020; border: 1px solid #f5b8b8; }}
.status-banner .cancel-reason {{ font-weight: 400; font-size: 10px; margin-top: 3px; }}
</style>
</head>
<body><div class="receipt {template_cls}">{body}</div></body>
</html>"#,
        title = esc(title),
        template_cls = template_cls,
        body = body,
        logo_w = logo_w,
        logo_h = logo_h,
        logo_font = logo_font,
        c_store_name = c_store_name,
        c_store_sub = c_store_sub,
        c_store_detail = c_store_detail,
        classic_detail_line_height = classic_detail_line_height,
        classic_rule_margin = classic_rule_margin,
        c_meta = c_meta,
        classic_meta_line_height = classic_meta_line_height,
        c_sec_head = c_sec_head,
        classic_header_weight = classic_header_weight,
        classic_header_letter_spacing = classic_header_letter_spacing,
        classic_section_padding_y = classic_section_padding_y,
        classic_section_margin_top = classic_section_margin_top,
        classic_section_margin_bottom = classic_section_margin_bottom,
        c_item = c_item,
        classic_item_margin_bottom = classic_item_margin_bottom,
        c_item_mods = c_item_mods,
        classic_item_mods_margin_top = classic_item_mods_margin_top,
        c_table = c_table,
        classic_table_cell_padding = classic_table_cell_padding,
        c_grand = c_grand,
        c_footer = c_footer,
        classic_footer_margin_top = classic_footer_margin_top,
        classic_footer_line_height = classic_footer_line_height,
    )
}

/// Build the HTML for the status banner shown at the top of completed / canceled
/// receipts. Returns an empty string when `doc.status_label` is `None`.
fn build_status_banner_html(doc: &OrderReceiptDoc, lang: &str) -> String {
    let Some(ref raw_label) = doc.status_label else {
        return String::new();
    };
    let label = status_label_text(lang, raw_label);
    let css_class = if raw_label.to_uppercase().contains("CANCEL") {
        "canceled"
    } else {
        "completed"
    };
    let reason_html = doc
        .cancellation_reason
        .as_deref()
        .filter(|r| !r.is_empty())
        .map(|r| format!("<div class=\"cancel-reason\">{}</div>", esc(r)))
        .unwrap_or_default();
    format!(
        "<div class=\"status-banner {css_class}\"><div>{}</div>{reason_html}</div>",
        esc(&label)
    )
}

/// The print pipeline marks completed/canceled receipts with a fixed English
/// label; it prints in the receipt language (founder, 13/10/2026).
fn status_label_text(lang: &str, label: &str) -> String {
    match label {
        "\u{2713} COMPLETED" => format!("\u{2713} {}", receipt_label(lang, "COMPLETED")),
        "\u{2717} CANCELED" => format!("\u{2717} {}", receipt_label(lang, "CANCELED")),
        other => other.to_string(),
    }
}

/// Checkout amounts belong to the frozen shift, never to a later store setting.
pub(crate) fn apply_document_currency(document: &ReceiptDocument, cfg: &mut LayoutConfig) {
    let currency = match document {
        ReceiptDocument::OrderReceipt(doc) | ReceiptDocument::DeliverySlip(doc)
            if doc.currency.is_some() =>
        {
            doc.currency.as_deref()
        }
        ReceiptDocument::ShiftCheckout(doc) => doc.currency.as_deref(),
        ReceiptDocument::ZReport(doc) => doc.currency.as_deref(),
        _ => return,
    };
    cfg.currency_symbol = currency
        .map(printed_currency_suffix)
        .unwrap_or_else(|| " ?".to_string());
}

fn document_layout<'a>(
    document: &ReceiptDocument,
    cfg: &'a LayoutConfig,
) -> std::borrow::Cow<'a, LayoutConfig> {
    if matches!(
        document,
        ReceiptDocument::ShiftCheckout(_)
            | ReceiptDocument::ZReport(_)
            | ReceiptDocument::OrderReceipt(OrderReceiptDoc {
                currency: Some(_),
                ..
            })
            | ReceiptDocument::DeliverySlip(OrderReceiptDoc {
                currency: Some(_),
                ..
            })
    ) {
        let mut recorded = cfg.clone();
        apply_document_currency(document, &mut recorded);
        std::borrow::Cow::Owned(recorded)
    } else {
        std::borrow::Cow::Borrowed(cfg)
    }
}

fn append_box_logo_html(body: &mut String, doc: &OrderReceiptDoc, lang: &str) {
    let Some(info) = doc
        .platform_slip
        .as_ref()
        .filter(|info| info.plugin.trim().eq_ignore_ascii_case("box"))
    else {
        return;
    };
    body.push_str(&format!(
        "<div class=\"center\"><img alt=\"BOX\" style=\"width:28%;max-width:90px;height:auto\" src=\"data:image/png;base64,{}\"></div>",
        BASE64_STANDARD.encode(BOX_LOGO_PNG),
    ));
    if let Some(code) = info
        .external_order_id
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
    {
        body.push_str(&format!(
            "<div class=\"center\"><strong>{}: {}</strong></div>",
            esc(receipt_label(lang, "Order Code")),
            esc(code),
        ));
    }
}

pub fn render_html(document: &ReceiptDocument, cfg: &LayoutConfig) -> String {
    let recorded_layout = document_layout(document, cfg);
    let cfg = recorded_layout.as_ref();
    let is_modern = cfg.template == ReceiptTemplate::Modern;
    let lang = cfg.language.as_str();
    let cur = cfg.currency_symbol.as_str();
    match document {
        ReceiptDocument::OrderReceipt(doc) => {
            let render_delivery_block = should_render_delivery_block(doc);
            let display_date = format_datetime_human(&doc.created_at, cfg.store_time_zone);
            let order_type_display = translate_order_type(lang, &doc.order_type);
            let delivery_method_only_payment = method_only_payment_label(doc, lang);
            let mut body = String::new();
            let banner = build_status_banner_html(doc, lang);
            body.push_str(&banner);
            append_box_logo_html(&mut body, doc, lang);
            append_html_header_block(&mut body, cfg, lang, cfg.show_logo, true);

            if is_modern {
                // ── Modern layout ──
                body.push_str("<hr>");
                body.push_str(&format!(
                    "<div style=\"text-align:center; margin-bottom:8px;\"><span class=\"order-type\">{}</span></div>",
                    esc(&order_type_display)
                ));
                body.push_str("<div class=\"meta-grid\">");
                body.push_str(&format!(
                    "<span class=\"k\">{}</span><span class=\"v\">#{}</span>",
                    esc(receipt_label(lang, "Order")),
                    esc(&doc.order_number)
                ));
                body.push_str(&format!(
                    "<span class=\"k\">{}</span><span class=\"v\">{}</span>",
                    esc(receipt_label(lang, "Date")),
                    esc(&display_date)
                ));
                if let Some(table) = doc
                    .table_number
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<span class=\"k\">{}</span><span class=\"v\">{}</span>",
                        esc(receipt_label(lang, "Table")),
                        esc(table)
                    ));
                }
                if let Some(customer) = doc
                    .customer_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<span class=\"k\">{}</span><span class=\"v\">{}</span>",
                        esc(receipt_label(lang, "Customer")),
                        esc(customer)
                    ));
                }
                if let Some(phone) = doc
                    .customer_phone
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    if !render_delivery_block {
                        body.push_str(&format!(
                            "<span class=\"k\">{}</span><span class=\"v\">{}</span>",
                            esc(receipt_label(lang, "Phone")),
                            esc(phone)
                        ));
                    }
                }
                body.push_str("</div>"); // close meta-grid
                append_platform_comment_html(&mut body, doc, lang, cfg.paper_width.chars());

                // Delivery block (modern)
                if render_delivery_block {
                    body.push_str("<hr class=\"thin\">");
                    body.push_str(&format!(
                        "<div class=\"sec-head\">{}</div>",
                        esc(receipt_label(lang, "DELIVERY"))
                    ));
                    body.push_str("<div class=\"meta-grid\">");
                    for (key, val) in delivery_fields(doc, lang) {
                        body.push_str(&format!(
                            "<span class=\"k\">{}</span><span class=\"v\">{}</span>",
                            esc(key),
                            esc(val)
                        ));
                    }
                    body.push_str("</div>");
                }
                let order_notes = order_notes_after_platform_comment(doc, lang);
                if !order_notes.is_empty() {
                    body.push_str("<hr class=\"thin\">");
                    for note in &order_notes {
                        body.push_str(&format!(
                            "<div class=\"item-mods\"><u>{}: {}</u></div>",
                            esc(receipt_label(lang, "Note")),
                            esc(note)
                        ));
                    }
                }

                // Items section
                body.push_str("<hr class=\"thin\">");
                body.push_str(&format!(
                    "<div class=\"sec-head\">{}</div>",
                    esc(receipt_label(lang, "Order"))
                ));
                if doc.items.is_empty() {
                    body.push_str(&format!(
                        "<div class=\"item\"><div class=\"item-mods\">{}</div></div>",
                        esc(receipt_label(lang, "No items"))
                    ));
                } else {
                    for item in &doc.items {
                        body.push_str("<div class=\"item\"><div class=\"item-row\">");
                        if let Some(cat_line) = category_line(lang, item) {
                            body.push_str(&format!(
                                "<span class=\"item-mods\"><strong>{}</strong></span>",
                                esc(&cat_line)
                            ));
                        }
                        body.push_str(&format!(
                            "<span class=\"item-name\">{}\u{00D7} {}</span>",
                            qty(item.quantity),
                            esc(&item.name)
                        ));
                        body.push_str(&format!(
                            "<span class=\"item-price\">{}</span>",
                            receipt_item_amount(item, money_with_currency(item.total, cur))
                        ));
                        body.push_str("</div>");
                        append_customizations_html_v2(&mut body, item, lang, !doc.kiosk_slip);
                        if let Some(note) = item
                            .note
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            body.push_str(&format!(
                                "<div class=\"item-mods\"><u>{}: {}</u></div>",
                                esc(receipt_label(lang, "Note")),
                                esc(note)
                            ));
                        }
                        body.push_str("</div>");
                    }
                }

                // Totals
                body.push_str("<hr>");
                body.push_str("<table>");
                for legend in &doc.vat_legend {
                    body.push_str(&format!("<div>{}</div>", esc(legend)));
                }
                for total in &doc.totals {
                    let label = total_label_text(lang, total);
                    if total.emphasize {
                        body.push_str(&format!(
                            "<tr class=\"grand\"><td>{}</td><td class=\"r\">{}</td></tr>",
                            esc(&label),
                            html_order_total_money(doc, cfg, total.amount, cur)
                        ));
                    } else {
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td class=\"r\">{}</td></tr>",
                            esc(&label),
                            html_order_total_money(doc, cfg, total.amount, cur)
                        ));
                    }
                }
                body.push_str("</table>");

                // Payments
                body.push_str("<hr class=\"thin\">");
                if let Some(method_label) = delivery_method_only_payment.as_deref() {
                    body.push_str(&format!(
                        "<div class=\"center\"><strong>{}</strong></div>",
                        esc(method_label)
                    ));
                } else {
                    body.push_str("<table>");
                    if doc.payments.is_empty() {
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td></td></tr>",
                            esc(receipt_label(lang, "No payment recorded"))
                        ));
                    } else {
                        for payment in &doc.payments {
                            let label = receipt_label(lang, &payment.label);
                            // Use "change" class for Received/Change rows
                            let is_change = payment.label.eq_ignore_ascii_case("Change")
                                || payment.label == "\u{03A1}\u{03AD}\u{03C3}\u{03C4}\u{03B1}";
                            if payment_amount_unknown(payment) {
                                body.push_str(&format!(
                                    "<tr><td class=\"dim\">{}</td><td class=\"r\"></td></tr>",
                                    esc(label)
                                ));
                                continue;
                            }
                            if is_change {
                                body.push_str(&format!(
                                    "<tr class=\"change\"><td>{}</td><td class=\"r\">{}</td></tr>",
                                    esc(label),
                                    money_with_currency(payment.amount, cur)
                                ));
                            } else {
                                body.push_str(&format!(
                                    "<tr><td class=\"dim\">{}</td><td class=\"r\">{}</td></tr>",
                                    esc(label),
                                    money_with_currency(payment.amount, cur)
                                ));
                            }
                        }
                    }
                    if let Some(masked) = doc
                        .masked_card
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td class=\"r\">{}</td></tr>",
                            esc(receipt_label(lang, "Card")),
                            esc(masked)
                        ));
                    }
                    body.push_str("</table>");
                }

                // Adjustments
                if !doc.adjustments.is_empty() {
                    body.push_str("<hr class=\"thin\">");
                    body.push_str("<table>");
                    for adj in &doc.adjustments {
                        let label = receipt_label(lang, &adj.label);
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td class=\"r\">-{}</td></tr>",
                            esc(label),
                            money_with_currency(adj.amount, cur)
                        ));
                    }
                    body.push_str("</table>");
                }
            } else {
                // ── Classic layout ──
                body.push_str("<hr class=\"solid\">");
                body.push_str("<div class=\"meta-line\">");
                body.push_str(&format!(
                    "<b>{}:</b> #{}<br>",
                    esc(receipt_label(lang, "Order")),
                    esc(&doc.order_number)
                ));
                body.push_str(&format!(
                    "<b>{}:</b> {} &nbsp;&nbsp;&nbsp; <b>{}:</b> {}",
                    esc(receipt_label(lang, "Type")),
                    esc(&order_type_display),
                    esc(receipt_label(lang, "Date")),
                    esc(&display_date)
                ));
                if let Some(table) = doc
                    .table_number
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<br><b>{}:</b> {}",
                        esc(receipt_label(lang, "Table")),
                        esc(table)
                    ));
                }
                if let Some(customer) = doc
                    .customer_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<br><b>{}:</b> {}",
                        esc(receipt_label(lang, "Customer")),
                        esc(customer)
                    ));
                }
                if let Some(phone) = doc
                    .customer_phone
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    if !render_delivery_block {
                        body.push_str(&format!(
                            "<br><b>{}:</b> {}",
                            esc(receipt_label(lang, "Phone")),
                            esc(phone)
                        ));
                    }
                }
                body.push_str("</div>"); // close meta-line
                append_platform_comment_html(&mut body, doc, lang, cfg.paper_width.chars());

                // Delivery block (classic)
                if render_delivery_block {
                    body.push_str(&format!(
                        "<div class=\"sec-head\">[ {} ]</div>",
                        esc(receipt_label(lang, "DELIVERY"))
                    ));
                    body.push_str("<div class=\"meta-line\">");
                    for (key, val) in delivery_fields(doc, lang) {
                        body.push_str(&format!("<b>{}:</b> {}<br>", esc(key), esc(val)));
                    }
                    body.push_str("</div>");
                }
                let order_notes = order_notes_after_platform_comment(doc, lang);
                if !order_notes.is_empty() {
                    body.push_str("<div class=\"meta-line\">");
                    for note in &order_notes {
                        body.push_str(&format!(
                            "<u><b>{}:</b> {}</u><br>",
                            esc(receipt_label(lang, "Note")),
                            esc(note)
                        ));
                    }
                    body.push_str("</div>");
                }

                // Items section
                body.push_str(&format!(
                    "<div class=\"sec-head\">[ {} ]</div>",
                    esc(receipt_label(lang, "ITEMS"))
                ));
                if doc.items.is_empty() {
                    body.push_str(&format!(
                        "<div class=\"item\"><div class=\"item-mods\">{}</div></div>",
                        esc(receipt_label(lang, "No items"))
                    ));
                } else {
                    for item in &doc.items {
                        body.push_str("<div class=\"item\"><div class=\"item-row\">");
                        if let Some(cat_line) = category_line(lang, item) {
                            body.push_str(&format!(
                                "<span class=\"item-mods\"><strong>{}</strong></span>",
                                esc(&cat_line)
                            ));
                        }
                        body.push_str(&format!(
                            "<span class=\"item-name\">{}x {}</span>",
                            qty(item.quantity),
                            esc(&item.name)
                        ));
                        body.push_str(&format!(
                            "<span class=\"item-price\">{}</span>",
                            receipt_item_amount(item, money(item.total))
                        ));
                        body.push_str("</div>");
                        append_customizations_html_v2(&mut body, item, lang, !doc.kiosk_slip);
                        if let Some(note) = item
                            .note
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            body.push_str(&format!(
                                "<div class=\"item-mods\"><u>{}: {}</u></div>",
                                esc(receipt_label(lang, "Note")),
                                esc(note)
                            ));
                        }
                        body.push_str("</div>");
                    }
                }

                // Totals
                body.push_str(&format!(
                    "<div class=\"sec-head\">[ {} ]</div>",
                    esc(receipt_label(lang, "TOTALS"))
                ));
                body.push_str("<table>");
                for legend in &doc.vat_legend {
                    body.push_str(&format!("<div>{}</div>", esc(legend)));
                }
                for total in &doc.totals {
                    let label = total_label_text(lang, total);
                    if total.emphasize {
                        body.push_str(&format!(
                            "<tr class=\"grand\"><td>{}</td><td class=\"r\">{}</td></tr>",
                            esc(&label),
                            html_order_total_money(doc, cfg, total.amount, "")
                        ));
                    } else {
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td class=\"r\">{}</td></tr>",
                            esc(&label),
                            html_order_total_money(doc, cfg, total.amount, "")
                        ));
                    }
                }
                body.push_str("</table>");

                // Payments
                body.push_str(&format!(
                    "<div class=\"sec-head\">[ {} ]</div>",
                    esc(receipt_label(lang, "PAYMENT"))
                ));
                if let Some(method_label) = delivery_method_only_payment.as_deref() {
                    body.push_str(&format!(
                        "<div class=\"center\"><strong>{}</strong></div>",
                        esc(method_label)
                    ));
                } else {
                    body.push_str("<table>");
                    if doc.payments.is_empty() {
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td></td></tr>",
                            esc(receipt_label(lang, "No payment recorded"))
                        ));
                    } else {
                        for payment in &doc.payments {
                            let label = receipt_label(lang, &payment.label);
                            let is_change = payment.label.eq_ignore_ascii_case("Change")
                                || payment.label == "\u{03A1}\u{03AD}\u{03C3}\u{03C4}\u{03B1}";
                            if is_change {
                                body.push_str(&format!(
                                    "<tr class=\"change\"><td>{}</td><td class=\"r\">{}</td></tr>",
                                    esc(label),
                                    money(payment.amount)
                                ));
                            } else {
                                body.push_str(&format!(
                                    "<tr><td class=\"dim\">{}</td><td class=\"r\">{}</td></tr>",
                                    esc(label),
                                    money(payment.amount)
                                ));
                            }
                        }
                    }
                    if let Some(masked) = doc
                        .masked_card
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td class=\"r\">{}</td></tr>",
                            esc(receipt_label(lang, "Card")),
                            esc(masked)
                        ));
                    }
                    body.push_str("</table>");
                }

                // Adjustments
                if !doc.adjustments.is_empty() {
                    body.push_str(&format!(
                        "<div class=\"sec-head\">[ {} ]</div>",
                        esc(receipt_label(lang, "ADJUSTMENTS"))
                    ));
                    body.push_str("<table>");
                    for adj in &doc.adjustments {
                        let label = receipt_label(lang, &adj.label);
                        body.push_str(&format!(
                            "<tr><td class=\"dim\">{}</td><td class=\"r\">-{}</td></tr>",
                            esc(label),
                            money(adj.amount)
                        ));
                    }
                    body.push_str("</table>");
                }
            }

            // QR code (both templates)
            if cfg.show_qr_code {
                if let Some(qr) = cfg
                    .qr_data
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div style=\"text-align:center;margin-top:8px;font-size:9px;color:#666\">QR: {}</div>",
                        esc(qr)
                    ));
                }
            }

            body.push_str(&format!(
                "<div style=\"text-align:center;font-weight:400\">{}</div>",
                esc(receipt_label(lang, "NOT A FISCAL RECEIPT"))
            ));
            // Footer
            let footer = cfg.footer_text.as_deref().unwrap_or("Thank you");
            let translated_footer = receipt_label(lang, footer);
            body.push_str(&format!(
                "<div class=\"footer\">{}</div>",
                esc(translated_footer)
            ));

            html_shell("Order Receipt", &body, cfg)
        }
        ReceiptDocument::RepairIntake(doc) => {
            let mut body = String::new();
            body.push_str(&format!(
                "<div class=\"status-banner canceled\">{}</div>",
                esc(receipt_label(lang, "NOT A FISCAL RECEIPT"))
            ));
            body.push_str(&format!(
                "<div class=\"sec-head\">{}</div><div class=\"meta-grid\">",
                esc(receipt_label(lang, "REPAIR INTAKE"))
            ));
            let received_at = format_datetime_human(&doc.received_at, cfg.store_time_zone);
            let due_at = doc
                .due_at
                .as_deref()
                .map(|value| format_datetime_human(value, cfg.store_time_zone));
            for (label, value) in [
                ("Repair", Some(doc.repair_number.as_str())),
                ("Customer", doc.customer_display_name.as_deref()),
                ("Device", Some(doc.safe_device_label.as_str())),
                ("Identifier", doc.masked_identifier.as_deref()),
                ("Received on", Some(received_at.as_str())),
                ("Due", due_at.as_deref()),
                ("Branch", Some(doc.branch_name.as_str())),
                ("Contact", doc.branch_contact.as_deref()),
            ] {
                if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
                    body.push_str(&format!(
                        "<span class=\"k\">{}</span><span class=\"v\">{}</span>",
                        esc(receipt_label(lang, label)),
                        esc(value)
                    ));
                }
            }
            body.push_str("</div>");
            body.push_str(&format!(
                "<div class=\"center\"><strong>REPAIR-ID</strong><br>{}</div>",
                esc(&doc.repair_id)
            ));
            if let Ok(barcode) = repair_barcode_svg(&doc.repair_id) {
                body.push_str(&format!(
                    "<div class=\"center repair-barcode\">{barcode}</div>"
                ));
            }
            html_shell("Non-fiscal Repair Intake", &body, cfg)
        }
        ReceiptDocument::RepairLabel(doc) => {
            let mut body = String::new();
            body.push_str(&format!(
                "<div class=\"status-banner canceled\">{}</div>",
                esc(receipt_label(lang, "NOT A FISCAL RECEIPT"))
            ));
            body.push_str(&format!(
                "<div class=\"center\"><strong>{}</strong><br>{}</div>",
                esc(&doc.repair_number),
                esc(&doc.safe_device_label)
            ));
            if let Some(masked) = doc
                .masked_identifier
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                body.push_str(&format!("<div class=\"center\">{}</div>", esc(masked)));
            }
            body.push_str(&format!(
                "<div class=\"center\"><strong>REPAIR-ID</strong><br>{}</div>",
                esc(&doc.repair_id)
            ));
            if let Ok(barcode) = repair_barcode_svg(&doc.repair_id) {
                body.push_str(&format!(
                    "<div class=\"center repair-barcode\">{barcode}</div>"
                ));
            }
            html_shell("Non-fiscal Repair Label", &body, cfg)
        }
        ReceiptDocument::SaleInvoice(doc) => {
            let mut body = String::new();
            for row in &doc.rows {
                match row {
                    SaleInvoiceRow::Title { text } => body.push_str(&format!(
                        "<div class=\"sec-head\" style=\"font-size:1.3em\">{}</div>",
                        esc(text)
                    )),
                    SaleInvoiceRow::Center { text, bold } => body.push_str(&format!(
                        "<div class=\"center\">{}{}{}</div>",
                        if *bold { "<strong>" } else { "" },
                        esc(text),
                        if *bold { "</strong>" } else { "" }
                    )),
                    SaleInvoiceRow::Text { text, bold } => body.push_str(&format!(
                        "<div style=\"white-space:pre-wrap\">{}{}{}</div>",
                        if *bold { "<strong>" } else { "" },
                        esc(text),
                        if *bold { "</strong>" } else { "" }
                    )),
                    SaleInvoiceRow::Pair { label, value, bold } => body.push_str(&format!(
                        "<table style=\"width:100%\"><tr{}><td>{}</td><td class=\"r\">{}</td></tr></table>",
                        if *bold { " class=\"grand\"" } else { "" },
                        esc(label),
                        esc(value)
                    )),
                    SaleInvoiceRow::Rule => body.push_str("<hr class=\"thin\">"),
                }
            }
            html_shell("Invoice", &body, cfg)
        }
        ReceiptDocument::KitchenTicket(doc) => {
            let lang = cfg.language.as_str();
            let mut body = String::new();
            append_html_header_block(&mut body, cfg, lang, cfg.show_logo, false);
            // Title
            body.push_str(&format!(
                "<div class=\"center\"><strong>{}</strong></div>",
                esc(receipt_label(lang, "KITCHEN TICKET"))
            ));
            // Order info
            body.push_str(&format!(
                "<div class=\"section\">\
                 <div class=\"line\"><span>{}</span><span>#{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>",
                esc(receipt_label(lang, "Order")),
                esc(&doc.order_number),
                esc(receipt_label(lang, "Type")),
                esc(&doc.order_type),
                esc(receipt_label(lang, "Date")),
                esc(&format_datetime_human(&doc.created_at, cfg.store_time_zone)),
            ));
            // Table number
            if let Some(table) = doc
                .table_number
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(receipt_label(lang, "Table")),
                    esc(table)
                ));
            }
            // Customer info
            if let Some(customer) = doc
                .customer_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(receipt_label(lang, "Customer")),
                    esc(customer)
                ));
            }
            if let Some(phone) = doc
                .customer_phone
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(receipt_label(lang, "Phone")),
                    esc(phone)
                ));
            }
            body.push_str("</div>");
            // Delivery section
            let is_delivery = doc.order_type.trim().eq_ignore_ascii_case("delivery");
            if is_delivery {
                body.push_str(&format!(
                    "<div class=\"section\"><h3>{}</h3>",
                    esc(receipt_label(lang, "DELIVERY"))
                ));
                // Driver first (bold value)
                if let Some(driver) = doc
                    .driver_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                        esc(receipt_label(lang, "Driver")),
                        esc(driver)
                    ));
                }
                // Address fields (bold values): Address → City → Postal → Floor → Ringer
                if let Some(address) = doc
                    .delivery_address
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                        esc(receipt_label(lang, "Address")),
                        esc(address)
                    ));
                }
                if let Some(city) = doc
                    .delivery_city
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                        esc(receipt_label(lang, "City")),
                        esc(city)
                    ));
                }
                if let Some(postal) = doc
                    .delivery_postal_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                        esc(receipt_label(lang, "Postal")),
                        esc(postal)
                    ));
                }
                if let Some(floor) = doc
                    .delivery_floor
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                        esc(receipt_label(lang, "Floor")),
                        esc(floor)
                    ));
                }
                if let Some(ringer) = doc
                    .name_on_ringer
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                        esc(receipt_label(lang, "Ringer")),
                        esc(ringer)
                    ));
                }
                body.push_str("</div>");
            }
            let order_notes = kitchen_order_note_lines(doc);
            if !order_notes.is_empty() {
                body.push_str("<div class=\"section\">");
                for note in &order_notes {
                    body.push_str(&format!(
                        "<div class=\"note\"><u>{}: {}</u></div>",
                        esc(receipt_label(lang, "Note")),
                        esc(note)
                    ));
                }
                body.push_str("</div>");
            }
            // Items section
            if is_modern {
                body.push_str(&format!(
                    "<div class=\"sec-head\">{}</div>",
                    esc(receipt_label(lang, "ITEMS"))
                ));
            } else {
                body.push_str(&format!(
                    "<div class=\"sec-head\">[ {} ]</div>",
                    esc(receipt_label(lang, "ITEMS"))
                ));
            }
            if doc.items.is_empty() {
                body.push_str(&format!(
                    "<div class=\"note\">{}</div>",
                    esc(receipt_label(lang, "No items"))
                ));
            } else {
                for item in &doc.items {
                    if let Some(cat_line) = category_line(lang, item) {
                        body.push_str(&format!(
                            "<div class=\"note\"><strong>{}</strong></div>",
                            esc(&cat_line)
                        ));
                    }
                    body.push_str(&format!(
                        "<div><strong>{}x {}</strong></div>",
                        qty(item.quantity),
                        esc(&item.name)
                    ));
                    append_customizations_html(&mut body, item, lang, true);
                    if let Some(note) = item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        body.push_str(&format!("<div class=\"note\"><u>{}</u></div>", esc(note)));
                    }
                }
            }
            body.push_str("</div>");
            html_shell(receipt_label(lang, "KITCHEN TICKET"), &body, cfg)
        }
        ReceiptDocument::DeliverySlip(doc) => {
            let lang = cfg.language.as_str();
            let cur = cfg.currency_symbol.as_str();
            let mut body = String::new();
            let banner = build_status_banner_html(doc, lang);
            body.push_str(&banner);
            append_box_logo_html(&mut body, doc, lang);
            append_html_header_block(&mut body, cfg, lang, cfg.show_logo, true);
            // Order info block
            body.push_str(&format!(
                "<div class=\"section\">\
                 <div class=\"center\"><strong>{} #{}</strong></div>\
                 <div class=\"center\">{}</div>\
                 <div class=\"center\">{}</div>\
                 </div>",
                esc(receipt_label(lang, "Order")),
                esc(&doc.order_number),
                esc(&format_datetime_human(&doc.created_at, cfg.store_time_zone)),
                esc(&doc.order_type),
            ));
            append_platform_comment_html(&mut body, doc, lang, cfg.paper_width.chars());
            // Delivery/customer info block
            body.push_str("<div class=\"section\">");
            for (label, value) in delivery_slip_info_lines(doc, lang) {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span><b>{}</b></span></div>",
                    esc(&label),
                    esc(&value)
                ));
            }
            body.push_str("</div>");
            let order_notes = order_notes_after_platform_comment(doc, lang);
            if !order_notes.is_empty() {
                body.push_str("<div class=\"section\">");
                for note in &order_notes {
                    body.push_str(&format!(
                        "<div class=\"note\"><u>{}: {}</u></div>",
                        esc(receipt_label(lang, "Note")),
                        esc(note)
                    ));
                }
                body.push_str("</div>");
            }
            // Items section
            body.push_str(&format!(
                "<div class=\"section\"><h3>{}</h3>",
                esc(receipt_label(lang, "ITEMS"))
            ));
            if doc.items.is_empty() {
                body.push_str(&format!(
                    "<div class=\"note\">{}</div>",
                    esc(receipt_label(lang, "No items"))
                ));
            } else {
                for item in &doc.items {
                    if let Some(cat_line) = category_line(lang, item) {
                        body.push_str(&format!(
                            "<div class=\"note\"><strong>{}</strong></div>",
                            esc(&cat_line)
                        ));
                    }
                    let has_customizations = item
                        .customizations
                        .iter()
                        .any(|c| !c.name.trim().is_empty());
                    if has_customizations {
                        // Item name + price on same line, customizations below
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(&item.name),
                            receipt_item_amount(item, money_with_currency(item.total, cur))
                        ));
                        append_customizations_html(&mut body, item, lang, !doc.kiosk_slip);
                    } else {
                        // Simple item: name + price
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(&item.name),
                            receipt_item_amount(item, money_with_currency(item.total, cur))
                        ));
                    }
                    if let Some(note) = item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        body.push_str(&format!("<div class=\"note\"><u>{}</u></div>", esc(note)));
                    }
                }
            }
            body.push_str("</div>");
            // Totals section
            body.push_str("<div class=\"section\">");
            for legend in &doc.vat_legend {
                body.push_str(&format!("<div>{}</div>", esc(legend)));
            }
            for line in &doc.totals {
                let label = total_label_text(lang, line);
                if line.emphasize {
                    body.push_str("<div style=\"border-top:3px double #111;border-bottom:3px double #111;padding:4px 0;margin-top:4px\">");
                    body.push_str(&format!(
                        "<div class=\"line\"><strong>{}</strong><strong>{}</strong></div>",
                        esc(&label),
                        html_order_total_money(doc, cfg, line.amount, cur)
                    ));
                    body.push_str("</div>");
                } else {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(&label),
                        html_order_total_money(doc, cfg, line.amount, cur)
                    ));
                }
            }
            body.push_str("</div>");
            body.push_str("<div class=\"section\">");
            if let Some(method_label) = method_only_payment_label(doc, lang) {
                body.push_str(&format!(
                    "<div class=\"center\"><strong>{}</strong></div>",
                    esc(&method_label)
                ));
            } else if doc.payments.is_empty() {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span></span></div>",
                    esc(receipt_label(lang, "No payment recorded"))
                ));
            } else {
                for payment in &doc.payments {
                    let label = receipt_label(lang, &payment.label);
                    if payment_amount_unknown(payment) {
                        body.push_str(&format!(
                            "<div class=\"center\"><strong>{}</strong></div>",
                            esc(label)
                        ));
                        continue;
                    }
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(label),
                        money_with_currency(payment.amount, cur)
                    ));
                }
                if let Some(masked) = doc
                    .masked_card
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(receipt_label(lang, "Card")),
                        esc(masked)
                    ));
                }
            }
            body.push_str("</div>");
            body.push_str(&format!(
                "<div style=\"text-align:center;font-weight:400\">{}</div>",
                esc(receipt_label(lang, "NOT A FISCAL RECEIPT"))
            ));
            // Footer
            body.push_str(&format!(
                "<div class=\"section center\">{}</div>",
                esc(cfg
                    .footer_text
                    .as_deref()
                    .unwrap_or(receipt_label(lang, "Thank you")))
            ));
            html_shell(receipt_label(lang, "DELIVERY SLIP"), &body, cfg)
        }
        ReceiptDocument::ShiftCheckout(doc) => {
            let role_display = receipt_role_text(lang, &doc.role_type);
            let mut body = format!(
                "<div class=\"center\"><strong>{}</strong></div><div class=\"section\">\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>",
                esc(receipt_label(lang, "SHIFT CHECKOUT")),
                esc(receipt_label(lang, "Role")),
                esc(&role_display),
                esc(receipt_label(lang, "Staff")),
                esc(&doc.staff_name),
                esc(receipt_label(lang, "Check-in")),
                esc(&format_datetime_human(&doc.check_in, cfg.store_time_zone)),
                esc(receipt_label(lang, "Check-out")),
                esc(&format_datetime_human(&doc.check_out, cfg.store_time_zone)),
            );
            if !should_render_minimal_shift_checkout(doc) {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(receipt_label(lang, "Currency")),
                    esc(cur.trim())
                ));
                if let Some(terminal_name) = non_empty_receipt_value(&doc.terminal_name) {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(receipt_label(lang, "Terminal")),
                        esc(terminal_name)
                    ));
                }
                if should_render_shift_checkout_driver_summary(doc) {
                    let tip_money = |amount| money_locale(amount, cfg.decimal_comma);
                    for row in driver_checkout_rows(&shift_checkout_driver_figures(doc)) {
                        if row.label_key == "Tips kept" && !doc.driver_kept_tip_lines.is_empty() {
                            body.push_str(&format!(
                                "<div><strong>{}</strong></div>",
                                esc(receipt_label(lang, "Tips kept"))
                            ));
                            for line in &doc.driver_kept_tip_lines {
                                body.push_str(&format!(
                                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                                    esc(&driver_kept_tip_label(lang, line)),
                                    tip_money(line.amount),
                                ));
                            }
                            body.push_str(&format!(
                                "<div class=\"line\"><strong>{}</strong><strong>{}</strong></div>",
                                esc(receipt_label(lang, "TOTAL")),
                                row.format(tip_money),
                            ));
                            continue;
                        }
                        body.push_str(&driver_checkout_row_html(lang, &row, cfg.decimal_comma));
                    }

                    if !doc.driver_deliveries.is_empty() {
                        body.push_str(&format!(
                            "</div><div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                            esc(receipt_label(lang, "DRIVER DELIVERIES"))
                        ));
                        for line in &doc.driver_deliveries {
                            let label = driver_delivery_label(line);
                            body.push_str(&format!(
                                "<div class=\"line\"><span>{}</span><span class=\"payment-value\"><span>{}</span>{}</span></div>",
                                esc(&label),
                                money_locale(line.total_amount, cfg.decimal_comma),
                                driver_payment_icon_html(&line.payment_method),
                            ));
                        }
                    }
                } else {
                    for (label, amount) in
                        waiter_checkout_tip_rows(lang, doc.waiter_kept_tips.as_ref())
                    {
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(&label),
                            money(amount)
                        ));
                    }
                    for row in shift_checkout_summary_rows(doc) {
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(receipt_label(lang, row.label_key)),
                            esc(&row.format(money)),
                        ));
                    }
                    if let Some(gift_close) = doc.gift_close.as_ref() {
                        body.push_str(&gift_close_rows_html(
                            gift_close_rows(gift_close, false, cfg.store_time_zone),
                            lang,
                        ));
                    } else {
                        for row in shift_checkout_drawer_rows(doc) {
                            body.push_str(&format!(
                                "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                                esc(receipt_label(lang, row.label_key)),
                                esc(&row.format(money)),
                            ));
                        }
                        if let Some(expected_amount) = doc.expected_amount {
                            body.push_str(&format!(
                                "<div class=\"line\"><strong>{}</strong><strong>{}</strong></div>",
                                esc(receipt_label(lang, "Expected In Drawer")),
                                money(expected_amount),
                            ));
                        }
                    }
                    if should_render_shift_checkout_cashier_summary(doc) {
                        if !doc.staff_payout_lines.is_empty() {
                            body.push_str(&format!(
                                "</div><div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                                esc(receipt_label(lang, "STAFF PAYOUTS"))
                            ));
                            for payout in &doc.staff_payout_lines {
                                let role_label = receipt_role_text(lang, &payout.role_type);
                                let label = format!("{} ({})", payout.staff_name, role_label);
                                body.push_str(&format!(
                                    "<div class=\"line\"><span>{}</span><span>-{}</span></div>",
                                    esc(&label),
                                    money(payout.amount),
                                ));
                            }
                        }
                        if !doc.expense_lines.is_empty() {
                            body.push_str(&format!(
                                "</div><div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                                esc(receipt_label(lang, "EXPENSES"))
                            ));
                            for expense in &doc.expense_lines {
                                body.push_str(&format!(
                                    "<div class=\"line\"><span>{}</span><span>-{}</span></div>",
                                    esc(z_report_expense_reason(lang, &expense.reason)),
                                    money(expense.amount),
                                ));
                            }
                            body.push_str(&format!(
                                "<hr/><div class=\"line\"><strong>{}</strong><strong>-{}</strong></div>",
                                esc(receipt_label(lang, "Total Expenses")),
                                money(doc.total_expenses),
                            ));
                        }
                    }
                }
                if let Some(tips_received) = shift_checkout_tips_row(doc) {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(receipt_label(lang, "Tips Received")),
                        money(tips_received),
                    ));
                }
            }
            body.push_str("</div>");
            html_shell(receipt_label(lang, "SHIFT CHECKOUT"), &body, cfg)
        }
        ReceiptDocument::ZReport(doc) => {
            let sections = z_report_sections(doc);
            let visible_staff = z_report_visible_staff(doc);
            let shift_line = z_report_shift_line(doc, lang)
                .map(|(label, value)| {
                    format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(&label),
                        esc(&value)
                    )
                })
                .unwrap_or_default();
            let terminal_line = non_empty_receipt_value(&doc.terminal_name)
                .map(|terminal_name| {
                    format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(receipt_label(lang, "Terminal")),
                        esc(terminal_name)
                    )
                })
                .unwrap_or_default();
            // Offline week (founder 21/10/2026): a Z closed on this till
            // without a connection says so under its title until the server
            // confirms it.
            let pending_upload_line = if doc.pending_upload {
                format!(
                    "<div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, Z_PENDING_UPLOAD_LABEL))
                )
            } else {
                String::new()
            };
            let mut body = format!(
                "<div class=\"center\"><strong>{}</strong></div>{}\
                 <div class=\"section\">\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 {}{}\
                 </div>",
                esc(receipt_label(lang, "Z REPORT")),
                pending_upload_line,
                esc(receipt_label(lang, "Date")),
                esc(&doc.report_date),
                esc(receipt_label(lang, "Generated")),
                esc(&format_datetime_human(
                    &doc.generated_at,
                    cfg.store_time_zone
                )),
                shift_line,
                terminal_line,
            );
            for line in z_report_late_line(doc, lang)
                .into_iter()
                .chain(repair_checked_line(doc, lang))
            {
                body.push_str(&format!("<div>{}</div>", esc(&line)));
            }

            body.push_str(&format!(
                "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                esc(receipt_label(lang, "Currency")),
                esc(cfg.currency_symbol.trim())
            ));

            // Sales: Gross - deductions = Net, then "Of which VAT" and tips
            // (`z_report_sales_lines`; founder, 13 and 14/10/2026).
            body.push_str(&format!(
                "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>",
                esc(receipt_label(lang, "SALES")),
                esc(receipt_label(lang, "Orders")),
                doc.total_orders,
            ));
            for (label_key, amount, sign) in z_report_sales_lines(doc) {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(receipt_label(lang, label_key)),
                    format_z_sales_amount(amount, sign, money),
                ));
            }
            body.push_str("</div>");

            for (label, amount) in z_report_vat_lines(doc, lang, money) {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(&label),
                    esc(&amount)
                ));
            }

            let mut payments_html = String::new();
            for (label, amount) in z_report_payment_display_rows(doc, lang) {
                payments_html.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(&label),
                    money(amount),
                ));
            }
            // The payment-level total, named. SALES above is order money,
            // this is collected money — the slip now says which is which
            // instead of leaving two similar numbers to be read as one.
            if let Some(collected) = z_report_collected(doc) {
                payments_html.push_str(&format!(
                    "<div class=\"line\"><span><strong>{}</strong></span><span><strong>{}</strong></span></div>",
                    esc(receipt_label(lang, "Collected")),
                    money(collected),
                ));
            }
            if !payments_html.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>{}</div>",
                    esc(receipt_label(lang, "PAYMENTS")),
                    payments_html,
                ));
            }

            // Order breakdown: only order types that happened and that the
            // store's modules support.
            let order_type_rows = z_report_order_type_rows(doc);
            if !order_type_rows.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, "ORDER BREAKDOWN"))
                ));
                for (label_key, count, amount) in order_type_rows {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{} ({})</span><span>{}</span></div>",
                        esc(receipt_label(lang, label_key)),
                        count,
                        money(amount),
                    ));
                }
                body.push_str("</div>");
            }

            // Staff details come before the expense reconciliation.
            if !visible_staff.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, "STAFF"))
                ));
                for staff in &visible_staff {
                    let role_label = receipt_role_text(lang, &staff.role);
                    body.push_str(&format!(
                        "<div><strong>{} ({})</strong></div>",
                        esc(&staff.name),
                        esc(&role_label),
                    ));
                    if let Some(checkout) = &staff.driver_checkout {
                        if has_print_money(staff.staff_payment) {
                            body.push_str(&format!(
                                "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                                esc(receipt_label(lang, "Payout")),
                                money_locale(staff.staff_payment, cfg.decimal_comma),
                            ));
                        }
                        for row in driver_checkout_rows(checkout) {
                            body.push_str(&driver_checkout_row_html(lang, &row, cfg.decimal_comma));
                        }
                        continue;
                    }
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(receipt_label(lang, "Orders")),
                        staff.order_count,
                    ));
                    if let Some(collections) = &staff.net_collections {
                        for (index, row) in net_collections_rows(collections).iter().enumerate() {
                            let tag = if index == 0 { "strong" } else { "span" };
                            body.push_str(&format!(
                                "<div class=\"line\"><{tag}>{}</{tag}><{tag}>{}</{tag}></div>",
                                esc(receipt_label(lang, row.label_key)),
                                row.format(&money),
                            ));
                        }
                    } else {
                        // Staff detail keeps its orders and total; a payment
                        // method this person did not take prints no row.
                        for (label_key, amount) in
                            [("Cash", staff.cash_amount), ("Card", staff.card_amount)]
                        {
                            if has_print_money(amount) {
                                body.push_str(&format!(
                                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                                    esc(receipt_label(lang, label_key)),
                                    money(amount),
                                ));
                            }
                        }
                        body.push_str(&format!(
                            "<div class=\"line\"><strong>{}</strong><strong>{}</strong></div>",
                            esc(receipt_label(lang, "TOTAL")),
                            money(z_report_staff_payment_total(staff)),
                        ));
                        if has_print_money(staff.twint_amount) {
                            body.push_str(&format!(
                                "<div class=\"line\"><span>TWINT</span><span>{}</span></div>",
                                money(staff.twint_amount)
                            ));
                        }
                    }
                    if has_print_money(staff.staff_payment) {
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(receipt_label(lang, "Payout")),
                            money(staff.staff_payment),
                        ));
                    }
                    for (label, amount) in z_report_shift_tip_rows(staff) {
                        let translated = esc(receipt_label(lang, label));
                        let (label, amount) = if label == "Tips Received" {
                            (translated, money(amount))
                        } else {
                            (
                                format!("{translated}:"),
                                money_locale(amount, cfg.decimal_comma),
                            )
                        };
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{label}</span><span>{amount}</span></div>",
                        ));
                    }
                }
                body.push_str("</div>");
            }

            // Phone shifts of the unit, after the local staff (founder rule
            // 13/10/2026: phones hand over to the Main).
            if !doc.phone_shifts.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, "PHONE SHIFTS"))
                ));
                for shift in &doc.phone_shifts {
                    let (title, rows) = z_report_phone_shift_rows(lang, shift, &money);
                    body.push_str(&format!(
                        "<div><strong>{}</strong></div><div>{}</div>",
                        esc(&title),
                        esc(&z_report_phone_shift_time_range(shift, cfg.store_time_zone)),
                    ));
                    for (label, value) in rows {
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(&label),
                            esc(&value),
                        ));
                    }
                }
                body.push_str("</div>");
            }

            // Expense analysis includes staff-payment detail and one combined total.
            if sections.expenses {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, "EXPENSES"))
                ));
                for expense in &doc.expense_lines {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>-{}</span></div>",
                        esc(z_report_expense_reason(lang, &expense.reason)),
                        money(expense.amount),
                    ));
                }
                if !doc.staff_payment_lines.is_empty() || doc.staff_payments_total != 0.0 {
                    body.push_str(&format!(
                        "<div class=\"center\"><strong>{}</strong></div>",
                        esc(receipt_label(lang, "STAFF PAYMENT"))
                    ));
                    for payment in &doc.staff_payment_lines {
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>-{}</span></div>",
                            esc(&z_report_staff_payment_detail_label(lang, payment)),
                            money(payment.amount),
                        ));
                        if !payment.reason.trim().is_empty() {
                            body.push_str(&format!(
                                "<div class=\"line\"><span>&nbsp;&nbsp;{}: {}</span><span></span></div>",
                                esc(receipt_label(lang, "Note")),
                                esc(payment.reason.trim()),
                            ));
                        }
                    }
                }
                body.push_str(&format!(
                    "<hr/><div class=\"line\"><strong>{}</strong><strong>-{}</strong></div></div>",
                    esc(receipt_label(lang, "Total Expenses")),
                    money(z_report_total_expenses_including_staff(doc)),
                ));
            }

            if !doc.discarded_corrections.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><strong>{}</strong>",
                    esc(receipt_label(lang, "Discarded corrections without money"))
                ));
                for row in &doc.discarded_corrections {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(&z_report_discarded_label(row, lang)),
                        money(row["amountCents"].as_i64().unwrap_or(0) as f64 / 100.0)
                    ));
                }
                body.push_str("</div>");
            }

            // Tips by staff, after the staff payments (salon, 21/10/2026).
            let staff_tip_rows = z_report_staff_tip_rows(doc);
            if !staff_tip_rows.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, "TIPS BY STAFF"))
                ));
                for tip in staff_tip_rows {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(&tip.staff_name),
                        money(tip.amount),
                    ));
                }
                body.push_str("</div>");
            }

            // Platforms (efood/wolt/...): platform-fleet count+amount, own-driver
            // cash/card — mirrors the ΕΞΟΔΑ section shape.
            {
                let (platform_rows, platform_total) = z_report_platform_rows(doc, lang);
                if !platform_rows.is_empty() {
                    body.push_str(&format!(
                        "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                        esc(receipt_label(lang, "PLATFORMS"))
                    ));
                    for row in &platform_rows {
                        body.push_str(&format!(
                            "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                            esc(&row.label),
                            money(row.amount),
                        ));
                    }
                    body.push_str(&format!(
                        "<hr/><div class=\"line\"><strong>{}</strong><strong>{}</strong></div></div>",
                        esc(receipt_label(lang, "Platforms Total")),
                        money(platform_total),
                    ));
                }
            }

            // Cash drawer
            body.push_str(&format!(
                "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                esc(receipt_label(lang, "CASH DRAWER")),
            ));
            for row in z_report_drawer_equation_rows(doc) {
                let value = format_drawer_equation_amount(row, money);
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(receipt_label(lang, row.label_key)),
                    esc(&value),
                ));
            }
            body.push_str(&gift_close_rows_html(
                z_report_gift_drawer_rows(doc, false),
                lang,
            ));
            body.push_str(&format!(
                "<hr/>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>\
                 <div class=\"line\"><strong>{}</strong><strong>{}</strong></div>\
                 </div>",
                esc(receipt_label(lang, "Expected In Drawer")),
                money(doc.expected_cash),
                esc(receipt_label(lang, "Counted Cash")),
                money(doc.closing_cash),
                esc(receipt_label(lang, "Variance")),
                signed_money(doc.cash_variance, money),
            ));
            body.push_str(&z_report_gift_close_section_html(
                doc,
                lang,
                cfg.store_time_zone,
            ));

            // Ω4: the records a manager set aside, kept on this till.
            let not_on_server = z_report_not_on_server_rows(doc);
            if !not_on_server.is_empty() {
                body.push_str(&format!(
                    "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>",
                    esc(receipt_label(lang, Z_NOT_ON_SERVER_LABEL)),
                ));
                for (label_key, amount) in not_on_server {
                    body.push_str(&format!(
                        "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                        esc(receipt_label(lang, label_key)),
                        amount.map(money).unwrap_or_default(),
                    ));
                }
                body.push_str("</div>");
            }

            body.push_str(&format!(
                "<div class=\"section\"><div class=\"center\"><strong>{}</strong></div>\
                 <div class=\"line\"><span>{}</span><span>{}</span></div>",
                esc(receipt_label(lang, "TOTAL")),
                esc(receipt_label(lang, "Orders")),
                doc.total_orders,
            ));
            for (label, amount) in z_report_payment_display_rows(doc, lang) {
                body.push_str(&format!(
                    "<div class=\"line\"><span>{}</span><span>{}</span></div>",
                    esc(&label),
                    money(amount),
                ));
            }
            body.push_str(&format!(
                "<div class=\"line\"><strong>{}</strong><strong>{}</strong></div></div>",
                esc(receipt_label(lang, "Net")),
                money(doc.net_sales),
            ));

            html_shell(receipt_label(lang, "Z REPORT"), &body, cfg)
        }
    }
}

fn emit_rule(builder: &mut EscPosBuilder, width: usize, ch: char) {
    let line: String = std::iter::repeat(ch).take(width.max(8)).collect();
    builder.text(&line).lf();
}

fn emit_banner(builder: &mut EscPosBuilder, width: usize, ch: char, title: &str) {
    let width = width.max(8);
    let raw_title = title.trim();
    if raw_title.is_empty() {
        emit_rule(builder, width, ch);
        return;
    }

    let content = format!(" {raw_title} ");
    let content_len = content.chars().count();
    if content_len >= width {
        builder.text(raw_title).lf();
        return;
    }

    let fill_total = width - content_len;
    let left = fill_total / 2;
    let right = fill_total - left;
    let mut line = String::with_capacity(width);
    line.extend(std::iter::repeat(ch).take(left));
    line.push_str(&content);
    line.extend(std::iter::repeat(ch).take(right));
    builder.text(&line).lf();
}

fn emit_pair_internal(
    builder: &mut EscPosBuilder,
    label: &str,
    value: &str,
    width: usize,
    bold_value: bool,
) {
    let label = label.trim();
    let value = value.trim();
    if value.is_empty() {
        emit_wrapped(builder, label, width);
        return;
    }

    let value_len = value.chars().count();
    let label_len = label.chars().count();
    if label_len + value_len + 1 >= width {
        emit_wrapped(builder, label, width);
        for value_line in wrap(value, width) {
            if bold_value {
                builder
                    .right()
                    .bold(true)
                    .text(&value_line)
                    .bold(false)
                    .lf()
                    .left();
            } else {
                builder.right().text(&value_line).lf().left();
            }
        }
        return;
    }

    let max_label_width = width.saturating_sub(value_len + 1).max(8);
    let lines = wrap(label, max_label_width);
    if lines.is_empty() {
        if bold_value {
            builder
                .right()
                .bold(true)
                .text(value)
                .bold(false)
                .lf()
                .left();
        } else {
            builder.right().text(value).lf().left();
        }
        return;
    }

    for line in &lines[..lines.len().saturating_sub(1)] {
        builder.text(line).lf();
    }

    let tail = lines.last().map(String::as_str).unwrap_or_default();
    let tail_len = tail.chars().count();
    if tail_len + value_len < width {
        if bold_value {
            builder.text(tail);
            let gap = width.saturating_sub(tail_len + value_len);
            for _ in 0..gap {
                builder.text(" ");
            }
            builder.bold(true).text(value).bold(false).lf();
        } else {
            // Use passed `width` for gap calculation instead of `line_pair()`
            // which uses `self.paper.chars()` (not scaled for 2×2 text).
            builder.text(tail);
            let gap = width.saturating_sub(tail_len + value_len);
            for _ in 0..gap {
                builder.text(" ");
            }
            builder.text(value).lf();
        }
    } else {
        builder.text(tail).lf();
        if bold_value {
            builder
                .right()
                .bold(true)
                .text(value)
                .bold(false)
                .lf()
                .left();
        } else {
            builder.right().text(value).lf().left();
        }
    }
}

fn emit_pair(builder: &mut EscPosBuilder, label: &str, value: &str, width: usize) {
    emit_pair_internal(builder, label, value, width, false);
}

/// Like `emit_pair` but prints the value in bold.
fn emit_pair_bold(builder: &mut EscPosBuilder, label: &str, value: &str, width: usize) {
    emit_pair_internal(builder, label, value, width, true);
}

fn emit_wrapped(builder: &mut EscPosBuilder, text: &str, width: usize) {
    for line in wrap(text, width) {
        builder.text(&line).lf();
    }
}

fn emit_gift_close_rows(
    builder: &mut EscPosBuilder,
    rows: Vec<GiftCloseRow>,
    lang: &str,
    width: usize,
) {
    for row in rows {
        if row.rule_before {
            emit_rule(builder, width, '-');
        }
        if row.emphasize {
            emit_pair_bold(
                builder,
                receipt_label(lang, row.label_key),
                &row.value,
                width,
            );
        } else {
            emit_pair(
                builder,
                receipt_label(lang, row.label_key),
                &row.value,
                width,
            );
        }
    }
}

/// "Gift card drawer closes (confirmed)" section of a Z report: one block per
/// confirmed original. Emits nothing for an ordinary Z report.
fn emit_z_report_gift_close_section(
    builder: &mut EscPosBuilder,
    doc: &ZReportDoc,
    lang: &str,
    width: usize,
    comma: bool,
    zone: Option<chrono_tz::Tz>,
) {
    if doc.gift_close_lines.is_empty() {
        return;
    }
    emit_rule(builder, width, '-');
    builder
        .bold(true)
        .text(receipt_label(lang, "Gift card drawer closes (confirmed)"))
        .lf()
        .bold(false);
    for (index, line) in doc.gift_close_lines.iter().enumerate() {
        if index > 0 {
            emit_rule(builder, width, '-');
        }
        if let Some(staff_name) = gift_close_staff_name(line) {
            emit_pair(builder, receipt_label(lang, "Staff"), staff_name, width);
        }
        emit_gift_close_rows(builder, gift_close_rows(line, comma, zone), lang, width);
    }
}

fn wrap_centered_header(text: &str, width: usize) -> Vec<String> {
    let value = text.trim();
    if value.is_empty() {
        return vec![];
    }

    let max_width = width.max(8);
    if value.contains(',') {
        let mut lines: Vec<String> = Vec::new();
        let mut current = String::new();
        for segment in value
            .split(',')
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
        {
            let candidate = if current.is_empty() {
                segment.to_string()
            } else {
                format!("{current}, {segment}")
            };
            if candidate.chars().count() <= max_width {
                current = candidate;
                continue;
            }
            if !current.is_empty() {
                lines.push(current);
                current = segment.to_string();
            } else {
                lines.extend(wrap(segment, max_width));
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
        if !lines.is_empty() {
            return lines;
        }
    }

    wrap(value, max_width)
}

fn split_address_segments(value: &str) -> Vec<String> {
    value
        .split([',', '|', '\n', '\r'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn emit_centered_wrapped(builder: &mut EscPosBuilder, text: &str, width: usize) {
    for line in wrap_centered_header(text, width) {
        builder.center().text(&line).lf();
    }
}

#[derive(Debug, Clone, Copy)]
struct EscPosStyle {
    modern: bool,
    compact_width: bool,
    command_profile: CommandProfile,
    profile: EscPosVisualProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscPosDocumentTarget {
    OrderReceipt,
    DeliverySlip,
    Other,
}

impl EscPosDocumentTarget {
    fn is_customer_receipt(self) -> bool {
        matches!(self, Self::OrderReceipt | Self::DeliverySlip)
    }
}

#[derive(Debug, Clone, Copy)]
struct EscPosVisualProfile {
    block_rule: char,
    section_rule: char,
    bracket_sections: bool,
    section_spacing_lines: usize,
    focus_spacing_lines: usize,
    framed_totals: bool,
    strong_headers: bool,
    currency_on_all: bool,
}

fn escpos_document_target(document: &ReceiptDocument) -> EscPosDocumentTarget {
    match document {
        ReceiptDocument::OrderReceipt(_) => EscPosDocumentTarget::OrderReceipt,
        ReceiptDocument::DeliverySlip(_) => EscPosDocumentTarget::DeliverySlip,
        _ => EscPosDocumentTarget::Other,
    }
}

fn escpos_style(cfg: &LayoutConfig, doc_target: EscPosDocumentTarget) -> EscPosStyle {
    let modern = cfg.template == ReceiptTemplate::Modern;
    let classic_customer_layout = !modern && doc_target.is_customer_receipt();
    let (section_spacing_lines, focus_spacing_lines) = match cfg.layout_density {
        LayoutDensity::Compact => (0, 0),
        LayoutDensity::Balanced => (1, 0),
        LayoutDensity::Spacious => (1, 1),
    };
    let strong_headers = cfg.header_emphasis == HeaderEmphasis::Strong;
    let profile = if modern {
        EscPosVisualProfile {
            block_rule: '-',
            section_rule: '-',
            bracket_sections: false,
            section_spacing_lines,
            focus_spacing_lines,
            framed_totals: false,

            strong_headers,
            currency_on_all: false,
        }
    } else {
        EscPosVisualProfile {
            block_rule: if classic_customer_layout { '-' } else { '─' },
            section_rule: if classic_customer_layout { '-' } else { '─' },
            bracket_sections: false,
            section_spacing_lines,
            focus_spacing_lines,
            framed_totals: false,

            strong_headers,
            currency_on_all: false,
        }
    };

    EscPosStyle {
        modern,
        compact_width: cfg.paper_width.chars() <= 32,
        command_profile: cfg.command_profile,
        profile,
    }
}

fn can_scale_text(style: EscPosStyle) -> bool {
    style.command_profile == CommandProfile::FullStyle
}

fn should_use_large_item_text(style: EscPosStyle, width: usize, label: &str) -> bool {
    if !style.modern || style.compact_width || !can_scale_text(style) {
        return false;
    }
    label.chars().count() <= width.saturating_sub(6).max(8)
}

fn emit_section_header(builder: &mut EscPosBuilder, title: &str, style: EscPosStyle, width: usize) {
    let title_upper = title.trim().to_ascii_uppercase();
    for _ in 0..style.profile.section_spacing_lines {
        builder.lf();
    }
    if style.modern {
        // Modern: thin dash rule above + centered bold title (matches HTML preview)
        let rule = "-".repeat(width.max(8));
        builder.text(&rule).lf();
        builder.center();
        builder.bold(true).text(&title_upper).lf().bold(false);
        builder.left();
        return;
    }
    if !style.profile.bracket_sections {
        // Classic: left-aligned bold title + rule below
        let rule: String = std::iter::repeat(style.profile.section_rule)
            .take(width.max(8))
            .collect();
        builder.left();
        if style.profile.strong_headers {
            builder.bold(true);
        }
        builder.text(&title_upper).lf();
        if style.profile.strong_headers {
            builder.bold(false);
        }
        builder.text(&rule).lf();
        return;
    }

    // Bracket mode: [ TITLE ] between rules
    let rule: String = std::iter::repeat(style.profile.section_rule)
        .take(width.max(8))
        .collect();
    let banner = format!("[ {} ]", title_upper);
    builder.center();
    builder.text(&rule).lf();
    builder.bold(true).text(&banner).lf().bold(false);
    builder.text(&rule).lf();
    builder.left();

    for _ in 0..style.profile.section_spacing_lines {
        builder.lf();
    }
}

fn emit_item_line(
    builder: &mut EscPosBuilder,
    label: &str,
    value: &str,
    width: usize,
    style: EscPosStyle,
) {
    if style.modern {
        let large = should_use_large_item_text(style, width, label);
        builder.bold(true);
        if large {
            builder.double_height();
        }
        emit_pair(builder, label, value, width);
        if large {
            builder.normal_size();
        }
        builder.bold(false);
    } else {
        emit_pair(builder, label, value, width);
    }
}

fn emit_item_text(builder: &mut EscPosBuilder, text: &str, width: usize, style: EscPosStyle) {
    if style.modern {
        let large = should_use_large_item_text(style, width, text);
        builder.bold(true);
        if large {
            builder.double_height();
        }
        emit_wrapped(builder, text, width);
        if large {
            builder.normal_size();
        }
        builder.bold(false);
    } else {
        builder.bold(true);
        emit_wrapped(builder, text, width);
        builder.bold(false);
    }
}

fn emit_item_customizations_escpos(
    builder: &mut EscPosBuilder,
    item: &ReceiptItem,
    width: usize,
    lang: &str,
    show_prices: bool,
) {
    let (with_items, without_items) = split_customizations(item);

    if !with_items.is_empty() {
        for customization in with_items {
            emit_wrapped(
                builder,
                &format!(
                    "  + {}",
                    customization_display(lang, customization, show_prices)
                ),
                width,
            );
        }
    }

    if !without_items.is_empty() {
        emit_wrapped(
            builder,
            &format!("  - {}", receipt_label(lang, "Without")),
            width,
        );
        for customization in without_items {
            emit_wrapped(
                builder,
                &format!(
                    "    - {}",
                    customization_display(lang, customization, false)
                ),
                width,
            );
        }
    }
}

fn emit_header(
    builder: &mut EscPosBuilder,
    cfg: &LayoutConfig,
    style: EscPosStyle,
    doc_target: EscPosDocumentTarget,
    warnings: &mut Vec<RenderWarning>,
) {
    let vat_number_text = |number| {
        if doc_target.is_customer_receipt() {
            receipt_vat_number(cfg, number)
        } else {
            format!("{}: {number}", receipt_label(&cfg.language, "VAT"))
        }
    };
    if cfg.show_logo
        && cfg
            .logo_url
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
    {
        warnings.push(RenderWarning {
            code: "logo_unavailable".to_string(),
            message: "Logo enabled but URL missing; using text header fallback".to_string(),
        });
    }
    let header_width = if style.modern {
        cfg.paper_width.chars()
    } else {
        cfg.paper_width.chars() / 2
    };

    if style.modern {
        // ── Modern header ──────────────────────────────────────────────
        // Copy label
        if let Some(label) = cfg
            .copy_label
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            builder.center().bold(true).text(label).lf().bold(false);
        }
        // Address: bold centered, split on comma
        if let Some(address) = cfg
            .store_address
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            builder.center().bold(true);
            for part in address.split(',') {
                let part = part.trim();
                if !part.is_empty() {
                    builder.text(part).lf();
                }
            }
            builder.bold(false);
            emit_rule(builder, header_width, '-');
        }
        // Phone left-aligned, then AFM + ΔΟΥ
        let vat_val = cfg
            .vat_number
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let office_val = cfg
            .tax_office
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());

        let office_label = receipt_label(&cfg.language, "TAX_OFFICE");
        let phone_val = cfg
            .store_phone
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        builder.left();
        if let Some(phone) = phone_val {
            let phone_label = receipt_label(&cfg.language, "Phone");
            builder.text(&format!("{phone_label}: {phone}")).lf();
        }
        match (vat_val, office_val) {
            (Some(vat), Some(office)) => {
                builder
                    .text(&format!(
                        "{}   {office_label}: {office}",
                        vat_number_text(vat)
                    ))
                    .lf();
            }
            (Some(vat), None) => {
                builder.text(&vat_number_text(vat)).lf();
            }
            (None, Some(office)) => {
                builder.text(&format!("{office_label}: {office}")).lf();
            }
            (None, None) => {}
        }
    } else {
        // ── Classic header ─────────────────────────────────────────────
        // Logo is injected by print.rs before the receipt body.
        if doc_target.is_customer_receipt() {
            emit_rule(builder, header_width, style.profile.block_rule);
            if let Some(label) = cfg
                .copy_label
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                builder.center().bold(true).text(label).lf().bold(false);
            }
            let primary_line = header_primary_line(cfg);
            if !primary_line.is_empty() {
                builder.center().bold(true);
                emit_centered_wrapped(builder, primary_line, header_width);
                builder.bold(false);
            }
            emit_rule(builder, header_width, style.profile.block_rule);
            // Phone + VAT/DOY are left aligned in classic receipt v2.
            if let Some(address) = cfg
                .store_address
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                for segment in split_address_segments(address) {
                    emit_wrapped(builder, &segment, header_width);
                }
            }
            let phone_val = cfg
                .store_phone
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let vat_val = cfg
                .vat_number
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let office_val = cfg
                .tax_office
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());

            let office_label = receipt_label(&cfg.language, "TAX_OFFICE");
            builder.left();
            if let Some(phone) = phone_val {
                let phone_label = receipt_label(&cfg.language, "Phone");
                builder.text(&format!("{phone_label}: {phone}")).lf();
            }
            match (vat_val, office_val) {
                (Some(vat), Some(office)) => {
                    builder
                        .text(&format!(
                            "{}   {office_label}: {office}",
                            vat_number_text(vat)
                        ))
                        .lf();
                }
                (Some(vat), None) => {
                    builder.text(&vat_number_text(vat)).lf();
                }
                (None, Some(office)) => {
                    builder.text(&format!("{office_label}: {office}")).lf();
                }
                (None, None) => {}
            }
            emit_rule(builder, header_width, style.profile.block_rule);
        } else {
            // Top separator rule (legacy classic)
            emit_rule(builder, header_width, style.profile.block_rule);
            // Only show org name as fallback when no logo is configured.
            if !cfg.show_logo {
                let org = cfg.organization_name.trim();
                if !org.is_empty() {
                    builder.center().bold(true);
                    emit_centered_wrapped(builder, org, header_width);
                    builder.bold(false);
                }
                // Show subtitle (branch name) if different from org
                if let Some(subtitle) = cfg.store_subtitle.as_deref().map(str::trim).filter(|v| {
                    let org = cfg.organization_name.trim();
                    !v.is_empty() && *v != org && !v.eq_ignore_ascii_case(org)
                }) {
                    builder.center();
                    emit_centered_wrapped(builder, subtitle, header_width);
                }
            }
            // Copy label
            if let Some(label) = cfg
                .copy_label
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                builder.center().bold(true).text(label).lf().bold(false);
            }
            // Address: split on comma, each part bold centered
            if let Some(address) = cfg
                .store_address
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                builder.center().bold(true);
                for part in address.split(',') {
                    let part = part.trim();
                    if !part.is_empty() {
                        emit_centered_wrapped(builder, part, header_width);
                    }
                }
                builder.bold(false);
            }
            // Blank line after address
            builder.lf();
            // Phone centered
            let phone_val = cfg
                .store_phone
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            if let Some(phone) = phone_val {
                let phone_label = receipt_label(&cfg.language, "Phone");
                emit_centered_wrapped(builder, &format!("{phone_label}: {phone}"), header_width);
            }
            // AFM + ΔΟΥ centered (double-space separator, no pipe)
            let vat_val = cfg
                .vat_number
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let office_val = cfg
                .tax_office
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());

            let office_label = receipt_label(&cfg.language, "TAX_OFFICE");
            match (vat_val, office_val) {
                (Some(vat), Some(office)) => {
                    let combined = format!("{}   {office_label}: {office}", vat_number_text(vat));
                    emit_centered_wrapped(builder, &combined, header_width);
                }
                (Some(vat), None) => {
                    emit_centered_wrapped(builder, &vat_number_text(vat), header_width);
                }
                (None, Some(office)) => {
                    emit_centered_wrapped(
                        builder,
                        &format!("{office_label}: {office}"),
                        header_width,
                    );
                }
                (None, None) => {}
            }
        }
    }
    builder.left();
    // Classic customer receipts keep a compact handoff into the order banner.
    if !doc_target.is_customer_receipt() || style.modern {
        builder.lf();
    }
}

fn default_printable_width_dots_for_paper(paper: PaperWidth) -> u16 {
    match paper {
        PaperWidth::Mm58 => 384,
        PaperWidth::Mm80 => 576,
        PaperWidth::Mm112 => 832,
    }
}

pub fn uses_star_commands(
    brand: crate::printers::PrinterBrand,
    emulation_mode: ReceiptEmulationMode,
) -> bool {
    match emulation_mode {
        ReceiptEmulationMode::StarLine => true,
        ReceiptEmulationMode::Escpos => false,
        ReceiptEmulationMode::Auto => brand == crate::printers::PrinterBrand::Star,
    }
}

pub fn effective_code_page_brand(
    brand: crate::printers::PrinterBrand,
    emulation_mode: ReceiptEmulationMode,
) -> crate::printers::PrinterBrand {
    if uses_star_commands(brand, emulation_mode) {
        crate::printers::PrinterBrand::Star
    } else if brand == crate::printers::PrinterBrand::Star {
        crate::printers::PrinterBrand::Unknown
    } else {
        brand
    }
}

fn is_star_line_mode(cfg: &LayoutConfig) -> bool {
    uses_star_commands(cfg.detected_brand, cfg.emulation_mode)
}

#[derive(Debug, Clone, Copy)]
enum RasterTextWeight {
    Regular,
    Bold,
}

#[derive(Debug, Clone, Copy)]
struct RasterTextStyle {
    size_px: f32,
    line_height: i32,
    tracking_px: f32,
    weight: RasterTextWeight,
    ink: u8,
    apply_body_boldness: bool,
}

impl RasterTextStyle {
    fn with_ink(self, ink: u8) -> Self {
        Self { ink, ..self }
    }
}

#[derive(Debug, Clone, Copy)]
struct RasterExactPreset {
    top_inset: i32,
    bottom_padding: i32,
    small_gap: i32,
    medium_gap: i32,
    large_gap: i32,
    rule_dash_dots: i32,
    rule_gap_dots: i32,
    rule_thickness: i32,
    banner_padding_y: i32,
    short_star_count: usize,
    address_style: RasterTextStyle,
    contact_style: RasterTextStyle,
    banner_style: RasterTextStyle,
    meta_style: RasterTextStyle,
    section_style: RasterTextStyle,
    item_style: RasterTextStyle,
    customization_style: RasterTextStyle,
    subtotal_style: RasterTextStyle,
    total_style: RasterTextStyle,
    payment_style: RasterTextStyle,
    footer_star_style: RasterTextStyle,
    footer_text_style: RasterTextStyle,
}

fn raster_exact_preset_for_paper(paper: PaperWidth) -> RasterExactPreset {
    let scale = match paper {
        PaperWidth::Mm58 => 0.82_f32,
        PaperWidth::Mm80 => 1.0_f32,
        PaperWidth::Mm112 => 1.22_f32,
    };
    let scaled_i = |value: i32| ((value as f32) * scale).round() as i32;
    let style = |size_px: f32,
                 line_height: i32,
                 tracking_px: f32,
                 weight: RasterTextWeight,
                 apply_body_boldness: bool| {
        RasterTextStyle {
            size_px: size_px * scale,
            line_height: scaled_i(line_height).max(12),
            tracking_px: tracking_px * scale,
            weight,
            ink: 0,
            apply_body_boldness,
        }
    };

    RasterExactPreset {
        top_inset: scaled_i(20),
        bottom_padding: scaled_i(28),
        small_gap: scaled_i(3),
        medium_gap: scaled_i(7),
        large_gap: scaled_i(9),
        rule_dash_dots: scaled_i(8).max(3),
        rule_gap_dots: scaled_i(4).max(2),
        rule_thickness: scaled_i(2).max(1),
        banner_padding_y: scaled_i(4).max(2),
        short_star_count: 12,
        address_style: style(34.0, 42, 0.1, RasterTextWeight::Bold, false),
        contact_style: style(29.0, 36, 0.05, RasterTextWeight::Regular, true),
        banner_style: style(36.0, 44, 0.15, RasterTextWeight::Bold, false),
        meta_style: style(29.0, 36, 0.05, RasterTextWeight::Regular, true),
        section_style: style(33.0, 41, 0.1, RasterTextWeight::Bold, false),
        item_style: style(30.0, 38, 0.05, RasterTextWeight::Regular, true),
        customization_style: style(27.0, 34, 0.05, RasterTextWeight::Regular, true),
        subtotal_style: style(31.0, 39, 0.05, RasterTextWeight::Regular, true),
        total_style: style(44.0, 54, 0.15, RasterTextWeight::Bold, false),
        payment_style: style(31.0, 39, 0.05, RasterTextWeight::Regular, true),
        footer_star_style: style(22.0, 28, 0.1, RasterTextWeight::Regular, false),
        footer_text_style: style(30.0, 37, 0.05, RasterTextWeight::Regular, true),
    }
}

fn z_report_expense_total_style(preset: &RasterExactPreset) -> RasterTextStyle {
    // This is a section subtotal, not the report's final grand total.
    // Keep it bold and readable without making it larger than every
    // surrounding Z-report section.
    preset.section_style
}

fn classic_raster_spacing_scale(cfg: &LayoutConfig) -> f32 {
    if cfg.template != ReceiptTemplate::Classic {
        return 1.0;
    }

    let base = match cfg.layout_density {
        LayoutDensity::Compact => 0.9_f32,
        LayoutDensity::Balanced => 1.0_f32,
        LayoutDensity::Spacious => 1.18_f32,
    };

    base * cfg.layout_density_scale.clamp(0.7, 1.35)
}

fn raster_readability_scale(cfg: &LayoutConfig) -> f32 {
    if cfg.font_type == FontType::B
        && cfg.layout_density == LayoutDensity::Compact
        && cfg.header_emphasis == HeaderEmphasis::Normal
    {
        0.92
    } else if cfg.font_type == FontType::A
        && matches!(
            cfg.layout_density,
            LayoutDensity::Balanced | LayoutDensity::Spacious
        )
        && cfg.header_emphasis == HeaderEmphasis::Strong
    {
        1.28
    } else {
        1.00
    }
}

fn scale_raster_text_style(style: RasterTextStyle, scale: f32) -> RasterTextStyle {
    RasterTextStyle {
        size_px: (style.size_px * scale).max(8.0),
        line_height: ((style.line_height as f32) * scale).round().max(10.0) as i32,
        tracking_px: style.tracking_px * scale,
        ..style
    }
}

fn scale_raster_text_spacing(style: RasterTextStyle, scale: f32) -> RasterTextStyle {
    RasterTextStyle {
        line_height: ((style.line_height as f32) * scale).round().max(10.0) as i32,
        ..style
    }
}

fn scale_raster_exact_preset(mut preset: RasterExactPreset, scale: f32) -> RasterExactPreset {
    let scaled_i = |value: i32| ((value as f32) * scale).round().max(1.0) as i32;
    preset.top_inset = scaled_i(preset.top_inset);
    preset.bottom_padding = scaled_i(preset.bottom_padding);
    preset.small_gap = scaled_i(preset.small_gap);
    preset.medium_gap = scaled_i(preset.medium_gap);
    preset.large_gap = scaled_i(preset.large_gap);
    preset.rule_dash_dots = scaled_i(preset.rule_dash_dots).max(2);
    preset.rule_gap_dots = scaled_i(preset.rule_gap_dots).max(1);
    preset.rule_thickness = scaled_i(preset.rule_thickness).max(1);
    preset.banner_padding_y = scaled_i(preset.banner_padding_y).max(1);
    preset.address_style = scale_raster_text_style(preset.address_style, scale);
    preset.contact_style = scale_raster_text_style(preset.contact_style, scale);
    preset.banner_style = scale_raster_text_style(preset.banner_style, scale);
    preset.meta_style = scale_raster_text_style(preset.meta_style, scale);
    preset.section_style = scale_raster_text_style(preset.section_style, scale);
    preset.item_style = scale_raster_text_style(preset.item_style, scale);
    preset.customization_style = scale_raster_text_style(preset.customization_style, scale);
    preset.subtotal_style = scale_raster_text_style(preset.subtotal_style, scale);
    preset.total_style = scale_raster_text_style(preset.total_style, scale);
    preset.payment_style = scale_raster_text_style(preset.payment_style, scale);
    preset.footer_star_style = scale_raster_text_style(preset.footer_star_style, scale);
    preset.footer_text_style = scale_raster_text_style(preset.footer_text_style, scale);
    preset
}

fn scale_raster_exact_spacing(mut preset: RasterExactPreset, scale: f32) -> RasterExactPreset {
    let scaled_i = |value: i32| ((value as f32) * scale).round().max(1.0) as i32;
    preset.top_inset = scaled_i(preset.top_inset);
    preset.bottom_padding = scaled_i(preset.bottom_padding);
    preset.small_gap = scaled_i(preset.small_gap);
    preset.medium_gap = scaled_i(preset.medium_gap);
    preset.large_gap = scaled_i(preset.large_gap);
    preset.rule_dash_dots = scaled_i(preset.rule_dash_dots).max(2);
    preset.rule_gap_dots = scaled_i(preset.rule_gap_dots).max(1);
    preset.banner_padding_y = scaled_i(preset.banner_padding_y).max(1);
    preset.address_style = scale_raster_text_spacing(preset.address_style, scale);
    preset.contact_style = scale_raster_text_spacing(preset.contact_style, scale);
    preset.banner_style = scale_raster_text_spacing(preset.banner_style, scale);
    preset.meta_style = scale_raster_text_spacing(preset.meta_style, scale);
    preset.section_style = scale_raster_text_spacing(preset.section_style, scale);
    preset.item_style = scale_raster_text_spacing(preset.item_style, scale);
    preset.customization_style = scale_raster_text_spacing(preset.customization_style, scale);
    preset.subtotal_style = scale_raster_text_spacing(preset.subtotal_style, scale);
    preset.total_style = scale_raster_text_spacing(preset.total_style, scale);
    preset.payment_style = scale_raster_text_spacing(preset.payment_style, scale);
    preset.footer_star_style = scale_raster_text_spacing(preset.footer_star_style, scale);
    preset.footer_text_style = scale_raster_text_spacing(preset.footer_text_style, scale);
    preset
}

fn apply_raster_header_emphasis(
    mut preset: RasterExactPreset,
    cfg: &LayoutConfig,
) -> RasterExactPreset {
    if cfg.template != ReceiptTemplate::Classic {
        return preset;
    }

    let strong_headers = cfg.header_emphasis == HeaderEmphasis::Strong;
    let tracking_scale = if strong_headers { 1.0_f32 } else { 0.5_f32 };
    let header_weight = if strong_headers {
        RasterTextWeight::Bold
    } else {
        RasterTextWeight::Regular
    };
    let header_padding_scale = if strong_headers {
        1.0_f32
    } else {
        2.0_f32 / 3.0_f32
    };

    preset.banner_padding_y = ((preset.banner_padding_y as f32) * header_padding_scale)
        .round()
        .max(1.0) as i32;
    preset.address_style.weight = header_weight;
    preset.address_style.tracking_px *= tracking_scale;
    preset.banner_style.weight = header_weight;
    preset.banner_style.tracking_px *= tracking_scale;
    preset.section_style.weight = header_weight;
    preset.section_style.tracking_px *= tracking_scale;
    preset
}

fn raster_exact_preset_for_layout(cfg: &LayoutConfig) -> RasterExactPreset {
    let base = raster_exact_preset_for_paper(cfg.paper_width);
    // Apply user-configurable text_scale for classic layout so raster-exact
    // text is larger on thermal paper, then layer on the readability adjustment.
    let classic_scale = if cfg.template != ReceiptTemplate::Modern {
        cfg.text_scale
    } else {
        1.0
    };
    let preset = scale_raster_exact_preset(base, classic_scale * raster_readability_scale(cfg));
    let preset = scale_raster_exact_spacing(preset, classic_raster_spacing_scale(cfg));
    apply_raster_header_emphasis(preset, cfg)
}

fn body_boldness_offsets(weight: u32) -> &'static [(i32, i32)] {
    const NONE: &[(i32, i32)] = &[];
    const LEVEL_3: &[(i32, i32)] = &[(1, 0)];
    const LEVEL_4: &[(i32, i32)] = &[(1, 0), (0, 1)];
    const LEVEL_5: &[(i32, i32)] = &[(1, 0), (0, 1), (1, 1)];

    match weight {
        600 => LEVEL_3,
        700 => LEVEL_4,
        800.. => LEVEL_5,
        _ => NONE,
    }
}

struct RasterFonts {
    regular: ReceiptFont,
    bold: ReceiptFont,
}

/// Cached parsed TTF fonts — parsing embedded TTF bytes is expensive (~100-500ms
/// per font).  Since the fonts are static, we parse once and reuse forever.
fn cached_raster_fonts() -> &'static RasterFonts {
    use std::sync::OnceLock;
    static FONTS: OnceLock<RasterFonts> = OnceLock::new();
    FONTS.get_or_init(|| {
        let regular = ReceiptFont::parse(NOTO_SERIF_REGULAR_TTF)
            .expect("embedded Noto Serif Regular must parse");
        let bold =
            ReceiptFont::parse(NOTO_SERIF_BOLD_TTF).expect("embedded Noto Serif Bold must parse");
        RasterFonts { regular, bold }
    })
}

impl RasterFonts {
    fn load() -> Result<&'static Self, String> {
        Ok(cached_raster_fonts())
    }

    fn font(&self, weight: RasterTextWeight) -> &ReceiptFont {
        match weight {
            RasterTextWeight::Regular => &self.regular,
            RasterTextWeight::Bold => &self.bold,
        }
    }

    fn supports_char(&self, ch: char) -> bool {
        if ch.is_whitespace() {
            return true;
        }
        self.regular.glyph_id(ch) != 0 && self.bold.glyph_id(ch) != 0
    }

    /// Test-only since 1.4.102: production draws through `sanitize_for_font`
    /// and never refuses a slip for a missing glyph.
    #[cfg(test)]
    fn missing_glyphs(&self, text: &str, weight: RasterTextWeight) -> usize {
        let font = self.font(weight);
        text.chars()
            .filter(|ch| !ch.is_whitespace() && font.glyph_id(*ch) == 0)
            .count()
    }

    /// The text as the embedded font can actually draw it.
    ///
    /// Live 06/09/2026 (efood #4854): a customer typed «πάρτε με τηλέφωνο 🫶»
    /// and the whole slip came out in text mode — unreadable Greek on that
    /// printer — because one emoji the font lacks made the raster render give
    /// up. A missing glyph is a property of one character, not of the slip:
    /// symbols and emoji are dropped, letters and digits the font cannot draw
    /// become «?», and the slip stays raster. The count of characters touched
    /// is returned so the composer can report it.
    fn sanitize_for_font(&self, text: &str, weight: RasterTextWeight) -> (String, usize) {
        let font = self.font(weight);
        let mut out = String::with_capacity(text.len());
        let mut touched = 0;
        for ch in text.chars() {
            if ch.is_whitespace() || font.glyph_id(ch) != 0 {
                out.push(ch);
            } else if ch.is_alphanumeric() {
                out.push('?');
                touched += 1;
            } else {
                touched += 1;
            }
        }
        (out, touched)
    }
}

fn wrap_pixels<F>(text: &str, max_width: i32, measure: F) -> Vec<String>
where
    F: Fn(&str) -> i32,
{
    let mut out = Vec::new();
    let width = max_width.max(8);

    for raw_line in text.replace('\t', " ").lines() {
        let line = raw_line.trim_end();
        if line.is_empty() {
            out.push(String::new());
            continue;
        }

        let indent_len = line.chars().take_while(|ch| *ch == ' ').count();
        let indent = " ".repeat(indent_len);
        let content = line.trim_start();
        let mut current = String::new();

        for token in content.split_whitespace() {
            let candidate = if current.is_empty() {
                format!("{indent}{token}")
            } else {
                format!("{current} {token}")
            };
            if measure(&candidate) <= width {
                current = candidate;
            } else {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }

                let chunks = split_token_pixels(token, &indent, width, &measure);
                let chunk_count = chunks.len();
                for (index, chunk) in chunks.into_iter().enumerate() {
                    if index + 1 == chunk_count {
                        current = chunk;
                    } else {
                        out.push(chunk);
                    }
                }
            }
        }

        if !current.is_empty() {
            out.push(current);
        }
    }

    if out.is_empty() {
        out.push(String::new());
    }
    out
}

struct TtfReceiptComposer {
    image: GrayImage,
    physical_width: i32,
    left_margin: i32,
    content_width: i32,
    y: i32,
    preset: RasterExactPreset,
    fonts: &'static RasterFonts,
    missing_glyph_count: usize,
    body_font_weight: u32,
}

impl TtfReceiptComposer {
    fn try_new(cfg: &LayoutConfig) -> Result<Self, String> {
        let fonts = RasterFonts::load()?;
        let preset = raster_exact_preset_for_layout(cfg);

        let physical_width = default_printable_width_dots_for_paper(cfg.paper_width) as i32;
        let mut left_margin = cfg.left_margin_dots as i32;
        if left_margin < 0 {
            left_margin = 0;
        }
        let mut content_width = cfg.printable_width_dots as i32;
        content_width = content_width.clamp(64, physical_width.max(64));
        if left_margin >= physical_width {
            left_margin = 0;
        }
        if left_margin + content_width > physical_width {
            content_width = (physical_width - left_margin).max(64);
        }

        Ok(Self {
            image: GrayImage::from_pixel(physical_width as u32, 9000, Luma([255])),
            physical_width,
            left_margin,
            content_width,
            y: preset.top_inset,
            preset,
            fonts,
            missing_glyph_count: 0,
            body_font_weight: cfg.body_font_weight,
        })
    }

    fn has_missing_glyphs(&self) -> bool {
        self.missing_glyph_count > 0
    }

    /// Characters the font could not draw were dropped or drawn as «?»; the
    /// slip still rendered. Said once, in the log, so a recurring source (a
    /// platform note full of emoji, a menu name in a script the font lacks)
    /// can be found without a single slip ever falling back to text mode.
    fn report_missing_glyphs(&self, context: &str) {
        if self.has_missing_glyphs() {
            tracing::warn!(
                context,
                characters = self.missing_glyph_count,
                "Receipt font lacked glyphs; they were dropped or drawn as ? and the slip stayed raster"
            );
        }
    }

    /// Blit a grayscale asset at (x, y), scaled to `target_w`; returns (w, h).
    fn blit_image_at(&mut self, img: &GrayImage, x: i32, y: i32, target_w: i32) -> (i32, i32) {
        let ratio = target_w as f32 / img.width().max(1) as f32;
        let target_h = ((img.height() as f32 * ratio).round() as i32).max(1);
        let scaled = image::imageops::resize(
            img,
            target_w.max(1) as u32,
            target_h as u32,
            image::imageops::FilterType::Triangle,
        );
        for (px, py, pixel) in scaled.enumerate_pixels() {
            if pixel.0[0] < 160 {
                let dx = x + px as i32;
                let dy = y + py as i32;
                if dx >= 0
                    && dy >= 0
                    && dx < self.image.width() as i32
                    && dy < self.image.height() as i32
                {
                    self.image.put_pixel(dx as u32, dy as u32, Luma([0]));
                }
            }
        }
        (target_w, target_h)
    }

    /// Centered image occupying `target_w` of the content width; advances y.
    fn draw_image_centered(&mut self, img: &GrayImage, target_w: i32, gap_below: i32) {
        let x = self.left_margin + (self.content_width - target_w) / 2;
        let (_, h) = self.blit_image_at(img, x, self.y, target_w);
        self.y += h + gap_below;
    }

    /// Word-wrapped text at a fixed x within `max_width`; returns the next y.
    /// Greedy word wrap into a column. A single word wider than the column
    /// (Greek street names like «ΚΩΝΣΤΑΝΤΙΝΟΥΠΟΛΕΩΣ») is hard-broken by
    /// characters instead of spilling into the neighbouring column.
    fn wrap_to_width(&self, text: &str, max_width: i32, style: RasterTextStyle) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut line = String::new();
        for word in text.split_whitespace() {
            let pieces: Vec<String> = if self.text_width(word, style) > max_width {
                let mut parts = Vec::new();
                let mut cur = String::new();
                for ch in word.chars() {
                    let mut candidate = cur.clone();
                    candidate.push(ch);
                    if self.text_width(&candidate, style) > max_width && !cur.is_empty() {
                        parts.push(std::mem::take(&mut cur));
                        cur.push(ch);
                    } else {
                        cur = candidate;
                    }
                }
                if !cur.is_empty() {
                    parts.push(cur);
                }
                parts
            } else {
                vec![word.to_string()]
            };
            for piece in pieces {
                let candidate = if line.is_empty() {
                    piece.clone()
                } else {
                    format!("{line} {piece}")
                };
                if self.text_width(&candidate, style) > max_width && !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                    line = piece;
                } else {
                    line = candidate;
                }
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
        lines
    }

    fn draw_wrapped_at(
        &mut self,
        text: &str,
        x: i32,
        max_width: i32,
        style: RasterTextStyle,
        mut y: i32,
    ) -> i32 {
        for line in self.wrap_to_width(text, max_width, style) {
            self.draw_text_at_position(&line, x, style, y);
            y += style.line_height;
        }
        y
    }

    /// Wrap within a column and center every produced line inside it. The
    /// platform slip's middle header column needs this: text centered over
    /// the full paper width runs under the flanking icons and their captions
    /// (field slip 28/08 — «ΔΙΚΟΣ ΣΑΣ ΔΙΑΝΟΜΕΑΣ» over «Πληρωμή με μετρητά»).
    fn draw_centered_wrapped_in(
        &mut self,
        text: &str,
        x: i32,
        max_width: i32,
        style: RasterTextStyle,
        mut y: i32,
    ) -> i32 {
        for text_line in self.wrap_to_width(text, max_width, style) {
            let w = self.text_width(&text_line, style);
            let cx = x + ((max_width - w).max(0)) / 2;
            self.draw_text_at_position(&text_line, cx, style, y);
            y += style.line_height;
        }
        y
    }

    /// A heavier separator, like the efood slip's section rules.
    fn draw_thick_rule(&mut self) {
        let y0 = self.y;
        for dy in 0..3 {
            for x in self.left_margin..(self.left_margin + self.content_width) {
                let yy = y0 + dy;
                if x >= 0
                    && yy >= 0
                    && (x as u32) < self.image.width()
                    && (yy as u32) < self.image.height()
                {
                    self.image.put_pixel(x as u32, yy as u32, Luma([0]));
                }
            }
        }
        self.y += 3 + self.preset.small_gap;
    }

    fn text_width(&self, text: &str, style: RasterTextStyle) -> i32 {
        let font = self.fonts.font(style.weight);
        // Measure what will be drawn (`draw_text_at_position` sanitises the
        // same way), so wrapping and drawing never disagree about a width.
        let (text, _) = self.fonts.sanitize_for_font(text, style.weight);
        let size_px = style.size_px.max(1.0);
        let mut width = 0.0_f32;
        for ch in text.chars() {
            width += font.advance_width(font.glyph_id(ch), size_px) + style.tracking_px;
        }
        if !text.is_empty() {
            width -= style.tracking_px.max(0.0);
        }
        width.max(0.0).ceil() as i32
    }

    fn blend_pixel(&mut self, x: i32, y: i32, ink: u8, alpha: f32) {
        if x < 0 || y < 0 || (x as u32) >= self.image.width() || (y as u32) >= self.image.height() {
            return;
        }
        let src = self.image.get_pixel(x as u32, y as u32).0[0] as f32;
        let dst = src + (ink as f32 - src) * alpha.clamp(0.0, 1.0);
        self.image.put_pixel(
            x as u32,
            y as u32,
            Luma([dst.round().clamp(0.0, 255.0) as u8]),
        );
    }

    fn draw_text_at_position(&mut self, text: &str, start_x: i32, style: RasterTextStyle, y: i32) {
        let (sanitized, touched) = self.fonts.sanitize_for_font(text, style.weight);
        self.missing_glyph_count += touched;
        let text = sanitized.trim_end();
        let fonts = self.fonts;
        let font = fonts.font(style.weight);
        let size_px = style.size_px.max(1.0);
        let baseline = y as f32 + font.ascent(size_px);
        let overdraw_offsets = if style.apply_body_boldness {
            body_boldness_offsets(self.body_font_weight)
        } else {
            &[]
        };

        let mut caret = start_x as f32;
        for ch in text.chars() {
            let glyph = font.glyph_id(ch);
            font.draw_glyph(glyph, size_px, caret, baseline, |px, py, value| {
                self.blend_pixel(px, py, style.ink, value);
                for (dx, dy) in overdraw_offsets {
                    self.blend_pixel(px + dx, py + dy, style.ink, value);
                }
            });
            caret += font.advance_width(glyph, size_px) + style.tracking_px;
        }
    }

    fn draw_text_at_y(&mut self, text: &str, align: BitmapAlign, style: RasterTextStyle, y: i32) {
        let text = text.trim_end();
        let text_w = self.text_width(text, style);
        let start_x = match align {
            BitmapAlign::Left => self.left_margin,
            BitmapAlign::Center => self.left_margin + (self.content_width - text_w).max(0) / 2,
            BitmapAlign::Right => self.left_margin + (self.content_width - text_w).max(0),
        };
        self.draw_text_at_position(text, start_x, style, y);
    }

    fn draw_text_line(&mut self, text: &str, align: BitmapAlign, style: RasterTextStyle) {
        self.draw_text_at_y(text, align, style, self.y);
        self.y += style.line_height;
    }

    fn draw_wrapped(&mut self, text: &str, align: BitmapAlign, style: RasterTextStyle) {
        let lines = wrap_pixels(text, self.content_width, |line| {
            self.text_width(line, style)
        });
        for line in lines {
            self.draw_text_line(&line, align, style);
        }
    }

    fn draw_pair(&mut self, label: &str, value: &str, style: RasterTextStyle) {
        self.draw_pair_with_right_reserve(label, value, style, 0);
    }

    fn draw_pair_with_right_reserve(
        &mut self,
        label: &str,
        value: &str,
        style: RasterTextStyle,
        right_reserve: i32,
    ) {
        let label = label.trim_end();
        let value = value.trim();
        if value.is_empty() {
            self.draw_wrapped(label, BitmapAlign::Left, style);
            return;
        }

        let value_text_w = self.text_width(value, style);
        let value_w = value_text_w + right_reserve.max(0);
        let pair_gap = (self.preset.medium_gap * 2).max(6);
        let label_text_w = self.text_width(label, style);
        if label_text_w + pair_gap + value_w > self.content_width {
            self.draw_wrapped(label, BitmapAlign::Left, style);
            let value_width = (self.content_width - right_reserve.max(0)).max(8);
            let lines = wrap_pixels(value, value_width, |line| self.text_width(line, style));
            for line in lines {
                let line_width = self.text_width(&line, style);
                let value_x = self.left_margin + value_width - line_width;
                self.draw_text_at_position(&line, value_x, style, self.y);
                self.y += style.line_height;
            }
            return;
        }

        let max_label_width = self.content_width - value_w - pair_gap;
        if max_label_width <= 24 {
            self.draw_wrapped(label, BitmapAlign::Left, style);
            let value_width = (self.content_width - right_reserve.max(0)).max(8);
            for line in wrap_pixels(value, value_width, |line| self.text_width(line, style)) {
                let line_width = self.text_width(&line, style);
                let value_x = self.left_margin + value_width - line_width;
                self.draw_text_at_position(&line, value_x, style, self.y);
                self.y += style.line_height;
            }
            return;
        }

        let lines = wrap_pixels(label, max_label_width, |line| self.text_width(line, style));
        if lines.is_empty() {
            self.draw_text_line(value, BitmapAlign::Right, style);
            return;
        }

        for line in &lines[..lines.len().saturating_sub(1)] {
            self.draw_text_line(line, BitmapAlign::Left, style);
        }

        let tail = lines.last().map(String::as_str).unwrap_or_default();
        let y = self.y;
        self.draw_text_at_y(tail, BitmapAlign::Left, style, y);
        let value_x = self.left_margin + self.content_width - right_reserve - value_text_w;
        self.draw_text_at_position(value, value_x, style, y);
        self.y += style.line_height;
    }

    fn draw_vector_dot(&mut self, center_x: i32, center_y: i32, radius: i32) {
        let radius = radius.max(1);
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= radius * radius {
                    self.blend_pixel(center_x + dx, center_y + dy, 0, 1.0);
                }
            }
        }
    }

    fn draw_vector_line(
        &mut self,
        start_x: i32,
        start_y: i32,
        end_x: i32,
        end_y: i32,
        stroke_radius: i32,
    ) {
        let dx = end_x - start_x;
        let dy = end_y - start_y;
        let steps = dx.abs().max(dy.abs()).max(1);
        for step in 0..=steps {
            let x = start_x + (dx * step) / steps;
            let y = start_y + (dy * step) / steps;
            self.draw_vector_dot(x, y, stroke_radius);
        }
    }

    fn draw_driver_payment_icon(&mut self, icon: DriverPaymentIcon, x: i32, y: i32, size: i32) {
        let size = size.max(16);
        let point = |px: i32, py: i32| {
            (
                x + ((px * size) as f32 / 24.0).round() as i32,
                y + ((py * size) as f32 / 24.0).round() as i32,
            )
        };
        let stroke_radius = ((size as f32 / 24.0).round() as i32).max(1);
        let outline: &[(i32, i32)] = match icon {
            DriverPaymentIcon::Cash => &[
                (4, 6),
                (20, 6),
                (22, 8),
                (22, 16),
                (20, 18),
                (4, 18),
                (2, 16),
                (2, 8),
                (4, 6),
            ],
            DriverPaymentIcon::Card => &[
                (4, 5),
                (20, 5),
                (22, 7),
                (22, 17),
                (20, 19),
                (4, 19),
                (2, 17),
                (2, 7),
                (4, 5),
            ],
        };
        for segment in outline.windows(2) {
            let (start_x, start_y) = point(segment[0].0, segment[0].1);
            let (end_x, end_y) = point(segment[1].0, segment[1].1);
            self.draw_vector_line(start_x, start_y, end_x, end_y, stroke_radius);
        }

        match icon {
            DriverPaymentIcon::Cash => {
                let (center_x, center_y) = point(12, 12);
                let radius = ((2 * size) as f32 / 24.0).round().max(2.0) as i32;
                let mut previous = point(14, 12);
                for step in 1..=24 {
                    let angle = std::f32::consts::TAU * step as f32 / 24.0;
                    let next = (
                        center_x + (angle.cos() * radius as f32).round() as i32,
                        center_y + (angle.sin() * radius as f32).round() as i32,
                    );
                    self.draw_vector_line(previous.0, previous.1, next.0, next.1, stroke_radius);
                    previous = next;
                }
                for (dot_x, dot_y) in [point(6, 12), point(18, 12)] {
                    self.draw_vector_dot(dot_x, dot_y, stroke_radius);
                }
            }
            DriverPaymentIcon::Card => {
                let (start_x, start_y) = point(2, 10);
                let (end_x, end_y) = point(22, 10);
                self.draw_vector_line(start_x, start_y, end_x, end_y, stroke_radius);
            }
        }
    }

    fn draw_driver_delivery_pair(
        &mut self,
        label: &str,
        amount: &str,
        payment_method: &str,
        style: RasterTextStyle,
    ) {
        let icons = driver_payment_icons(payment_method);
        let icon_size = ((style.size_px * 0.8).round() as i32).clamp(18, 32);
        let icon_gap = (icon_size / 6).max(3);
        let icons_width =
            icon_size * icons.len() as i32 + icon_gap * icons.len().saturating_sub(1) as i32;
        let right_reserve = icons_width + icon_gap;
        self.draw_pair_with_right_reserve(label, amount, style, right_reserve);

        let icon_y = self.y - style.line_height + (style.line_height - icon_size).max(0) / 2;
        let mut icon_x = self.left_margin + self.content_width - icons_width;
        for icon in icons {
            self.draw_driver_payment_icon(*icon, icon_x, icon_y, icon_size);
            icon_x += icon_size + icon_gap;
        }
    }

    fn draw_rule(&mut self) {
        let y = self.y + self.preset.contact_style.line_height / 2;
        let start = self.left_margin;
        let end = self.left_margin + self.content_width;
        let mut x = start;
        while x < end {
            let dash_end = (x + self.preset.rule_dash_dots).min(end);
            for px in x..dash_end {
                for dy in 0..self.preset.rule_thickness {
                    self.blend_pixel(px, y + dy, 0, 1.0);
                }
            }
            x += self.preset.rule_dash_dots + self.preset.rule_gap_dots;
        }
        self.y += self.preset.contact_style.line_height;
    }

    fn draw_repair_barcode(&mut self, repair_id: &str) -> Result<(), String> {
        let modules = repair_code39_pattern(repair_id)?;
        let module_width = (self.content_width / modules.len().max(1) as i32).max(1);
        let barcode_width = module_width * modules.len() as i32;
        let start_x = self.left_margin + (self.content_width - barcode_width).max(0) / 2;
        let height = 48;
        for (index, is_bar) in modules.iter().enumerate() {
            if !is_bar {
                continue;
            }
            let x = start_x + index as i32 * module_width;
            for px in x..(x + module_width) {
                for py in self.y..(self.y + height) {
                    self.blend_pixel(px, py, 0, 1.0);
                }
            }
        }
        self.y += height + self.preset.small_gap;
        Ok(())
    }

    fn draw_reverse_banner(&mut self, text: &str) {
        self.draw_reverse_banner_lines(&[text.to_string()]);
    }

    /// Lines of a reverse banner that is wider than the paper, broken at
    /// spaces, so the whole text stays inside one black block instead of
    /// running off the edge (the Greek repair notice at banner size).
    fn reverse_banner_lines(&self, text: &str) -> Vec<String> {
        let style = self.preset.banner_style;
        wrap_pixels(text, self.content_width, |line| {
            self.text_width(line, style)
        })
    }

    fn draw_wrapped_reverse_banner(&mut self, text: &str) {
        let lines = self.reverse_banner_lines(text);
        self.draw_reverse_banner_lines(&lines);
    }

    fn draw_reverse_banner_lines(&mut self, lines: &[String]) {
        let style = self.preset.banner_style;
        let line_count = lines.len().max(1) as i32;
        let banner_h = style.line_height * line_count + self.preset.banner_padding_y * 2;
        let top = self.y;
        for py in top..(top + banner_h) {
            for px in self.left_margin..(self.left_margin + self.content_width) {
                self.blend_pixel(px, py, 0, 1.0);
            }
        }
        for (index, line) in lines.iter().enumerate() {
            self.draw_text_at_y(
                line,
                BitmapAlign::Center,
                style.with_ink(255),
                top + self.preset.banner_padding_y + style.line_height * index as i32,
            );
        }
        self.y += banner_h + self.preset.small_gap;
    }

    fn add_gap(&mut self, dots: i32) {
        self.y += dots.max(0);
    }

    fn stars_for_width(&self, style: RasterTextStyle) -> usize {
        let star_w = self.text_width("*", style).max(1);
        (self.content_width / star_w).max(24) as usize
    }

    fn into_cropped(self) -> GrayImage {
        let final_height =
            (self.y + self.preset.bottom_padding).clamp(1, self.image.height() as i32) as u32;
        image::imageops::crop_imm(
            &self.image,
            0,
            0,
            self.physical_width.max(1) as u32,
            final_height,
        )
        .to_image()
    }
}

fn resolve_raster_currency_symbol(cfg: &LayoutConfig, fonts: &RasterFonts) -> String {
    // An unknown unit prints no symbol: never a hard-coded euro (13/10/2026).
    let mut symbol = cfg.currency_symbol.clone();
    if symbol.contains('\u{20AC}') && !fonts.supports_char('\u{20AC}') {
        symbol = symbol.replace('\u{20AC}', "EUR");
        if !symbol.contains(" EUR") {
            symbol = symbol.trim().replace("EUR", " EUR");
        }
    }
    symbol
}

fn glyph_for_char(ch: char) -> [u8; 8] {
    font8x8::BASIC_FONTS
        .get(ch)
        .or_else(|| font8x8::LATIN_FONTS.get(ch))
        .or_else(|| font8x8::GREEK_FONTS.get(ch))
        .or_else(|| font8x8::BOX_FONTS.get(ch))
        .or_else(|| font8x8::MISC_FONTS.get(ch))
        .unwrap_or_else(|| font8x8::BASIC_FONTS.get('?').unwrap_or([0; 8]))
}

#[allow(clippy::too_many_arguments)]
fn draw_bitmap_text(
    image: &mut GrayImage,
    text: &str,
    x: i32,
    y: i32,
    scale: u32,
    letter_spacing: i32,
    color: u8,
    bold: bool,
    extra_offsets: &[(i32, i32)],
) {
    let mut cursor_x = x;
    let scale_i32 = scale as i32;
    for ch in text.chars() {
        let glyph = glyph_for_char(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..8u8 {
                if bits & (1u8 << col) == 0 {
                    continue;
                }
                let px = cursor_x + col as i32 * scale_i32;
                let py = y + row as i32 * scale_i32;
                for dy in 0..scale_i32 {
                    for dx in 0..scale_i32 {
                        let tx = px + dx;
                        let ty = py + dy;
                        if tx >= 0
                            && ty >= 0
                            && (tx as u32) < image.width()
                            && (ty as u32) < image.height()
                        {
                            image.put_pixel(tx as u32, ty as u32, Luma([color]));
                        }
                        if bold {
                            let bx = tx + 1;
                            if bx >= 0
                                && ty >= 0
                                && (bx as u32) < image.width()
                                && (ty as u32) < image.height()
                            {
                                image.put_pixel(bx as u32, ty as u32, Luma([color]));
                            }
                        }
                        for (extra_x, extra_y) in extra_offsets {
                            let ox = tx + extra_x;
                            let oy = ty + extra_y;
                            if ox >= 0
                                && oy >= 0
                                && (ox as u32) < image.width()
                                && (oy as u32) < image.height()
                            {
                                image.put_pixel(ox as u32, oy as u32, Luma([color]));
                            }
                        }
                    }
                }
            }
        }
        cursor_x += 8 * scale_i32 + letter_spacing;
    }
}

fn bitmap_text_width(text: &str, scale: u32, letter_spacing: i32) -> i32 {
    let chars = text.chars().count() as i32;
    if chars == 0 {
        return 0;
    }
    chars * (8 * scale as i32 + letter_spacing) - letter_spacing
}

#[derive(Debug, Clone, Copy)]
enum BitmapAlign {
    Left,
    Center,
    Right,
}

struct BitmapReceiptComposer {
    image: GrayImage,
    physical_width: i32,
    left_margin: i32,
    content_width: i32,
    y: i32,
    normal_scale: u32,
    large_scale: u32,
    letter_spacing: i32,
    spacing_scale: f32,
    header_bold: bool,
    banner_padding_y: i32,
    body_font_weight: u32,
}

impl BitmapReceiptComposer {
    fn new(cfg: &LayoutConfig) -> Self {
        let physical_width = default_printable_width_dots_for_paper(cfg.paper_width) as i32;
        let readability_scale = raster_readability_scale(cfg);
        let spacing_scale = classic_raster_spacing_scale(cfg);
        let mut left_margin = cfg.left_margin_dots as i32;
        if left_margin < 0 {
            left_margin = 0;
        }
        let mut content_width = cfg.printable_width_dots as i32;
        content_width = content_width.clamp(64, physical_width.max(64));
        if left_margin >= physical_width {
            left_margin = 0;
        }
        if left_margin + content_width > physical_width {
            content_width = (physical_width - left_margin).max(64);
        }
        let (normal_scale, large_scale) = if readability_scale >= 1.20 {
            (3, 4)
        } else {
            (2, 3)
        };
        Self {
            image: GrayImage::from_pixel(physical_width as u32, 6000, Luma([255])),
            physical_width,
            left_margin,
            content_width,
            y: ((10.0 * readability_scale * spacing_scale).round() as i32).max(8),
            normal_scale,
            large_scale,
            letter_spacing: 2,
            spacing_scale,
            header_bold: cfg.header_emphasis == HeaderEmphasis::Strong,
            banner_padding_y: if cfg.header_emphasis == HeaderEmphasis::Strong {
                4
            } else {
                3
            },
            body_font_weight: cfg.body_font_weight,
        }
    }

    fn chars_per_line(&self) -> usize {
        let adv = (8 * self.normal_scale as i32 + self.letter_spacing).max(1);
        (self.content_width / adv).max(8) as usize
    }

    fn line_height_for_scale(&self, scale: u32) -> i32 {
        (((8 * scale as i32 + 6) as f32) * self.spacing_scale)
            .round()
            .max(10.0) as i32
    }

    fn draw_text_line_internal(
        &mut self,
        text: &str,
        align: BitmapAlign,
        bold: bool,
        scale: u32,
        color: u8,
        apply_body_boldness: bool,
    ) {
        let text = text.trim_end();
        let text_w = bitmap_text_width(text, scale, self.letter_spacing);
        let x = match align {
            BitmapAlign::Left => self.left_margin,
            BitmapAlign::Center => self.left_margin + (self.content_width - text_w).max(0) / 2,
            BitmapAlign::Right => self.left_margin + (self.content_width - text_w).max(0),
        };
        let extra_offsets = if apply_body_boldness {
            body_boldness_offsets(self.body_font_weight)
        } else {
            &[]
        };
        draw_bitmap_text(
            &mut self.image,
            text,
            x,
            self.y,
            scale,
            self.letter_spacing,
            color,
            bold,
            extra_offsets,
        );
        self.y += self.line_height_for_scale(scale);
    }

    fn draw_text_line(
        &mut self,
        text: &str,
        align: BitmapAlign,
        bold: bool,
        scale: u32,
        color: u8,
    ) {
        self.draw_text_line_internal(text, align, bold, scale, color, false);
    }

    fn draw_body_text_line(
        &mut self,
        text: &str,
        align: BitmapAlign,
        bold: bool,
        scale: u32,
        color: u8,
    ) {
        self.draw_text_line_internal(text, align, bold, scale, color, true);
    }

    fn draw_left_wrapped(&mut self, text: &str, bold: bool, scale: u32) {
        for line in wrap(text, self.chars_per_line()) {
            self.draw_text_line(&line, BitmapAlign::Left, bold, scale, 0);
        }
    }

    fn draw_left_wrapped_body(&mut self, text: &str, bold: bool, scale: u32) {
        for line in wrap(text, self.chars_per_line()) {
            self.draw_body_text_line(&line, BitmapAlign::Left, bold, scale, 0);
        }
    }

    fn draw_pair(&mut self, label: &str, value: &str, bold: bool, scale: u32) {
        self.draw_pair_internal(label, value, bold, scale, false);
    }

    fn draw_pair_body(&mut self, label: &str, value: &str, bold: bool, scale: u32) {
        self.draw_pair_internal(label, value, bold, scale, true);
    }

    fn draw_pair_internal(
        &mut self,
        label: &str,
        value: &str,
        bold: bool,
        scale: u32,
        apply_body_boldness: bool,
    ) {
        let label = label.trim();
        let value = value.trim();
        if value.is_empty() {
            if apply_body_boldness {
                self.draw_left_wrapped_body(label, bold, scale);
            } else {
                self.draw_left_wrapped(label, bold, scale);
            }
            return;
        }
        let width = self.chars_per_line();
        let value_len = value.chars().count();
        let label_len = label.chars().count();
        if label_len + value_len + 1 >= width {
            if apply_body_boldness {
                self.draw_left_wrapped_body(label, bold, scale);
                for value_line in wrap(value, width) {
                    self.draw_body_text_line(&value_line, BitmapAlign::Right, bold, scale, 0);
                }
            } else {
                self.draw_left_wrapped(label, bold, scale);
                for value_line in wrap(value, width) {
                    self.draw_text_line(&value_line, BitmapAlign::Right, bold, scale, 0);
                }
            }
            return;
        }
        let max_label_width = width.saturating_sub(value_len + 1).max(8);
        let lines = wrap(label, max_label_width);
        if lines.is_empty() {
            if apply_body_boldness {
                self.draw_body_text_line(value, BitmapAlign::Right, bold, scale, 0);
            } else {
                self.draw_text_line(value, BitmapAlign::Right, bold, scale, 0);
            }
            return;
        }
        for line in &lines[..lines.len().saturating_sub(1)] {
            if apply_body_boldness {
                self.draw_body_text_line(line, BitmapAlign::Left, bold, scale, 0);
            } else {
                self.draw_text_line(line, BitmapAlign::Left, bold, scale, 0);
            }
        }
        let tail = lines.last().map(String::as_str).unwrap_or_default();
        let tail_len = tail.chars().count();
        if tail_len + value_len < width {
            let gap = width.saturating_sub(tail_len + value_len);
            let merged = format!("{tail}{}{value}", " ".repeat(gap));
            if apply_body_boldness {
                self.draw_body_text_line(&merged, BitmapAlign::Left, bold, scale, 0);
            } else {
                self.draw_text_line(&merged, BitmapAlign::Left, bold, scale, 0);
            }
        } else if apply_body_boldness {
            self.draw_body_text_line(tail, BitmapAlign::Left, bold, scale, 0);
            self.draw_body_text_line(value, BitmapAlign::Right, bold, scale, 0);
        } else {
            self.draw_text_line(tail, BitmapAlign::Left, bold, scale, 0);
            self.draw_text_line(value, BitmapAlign::Right, bold, scale, 0);
        }
    }

    fn draw_rule(&mut self) {
        let y = self.y + self.line_height_for_scale(self.normal_scale) / 2;
        let start = self.left_margin;
        let end = self.left_margin + self.content_width;
        let mut x = start;
        while x < end {
            for dash in 0..4 {
                let px = x + dash;
                if px >= end {
                    break;
                }
                for dy in 0..2 {
                    let py = y + dy;
                    if px >= 0
                        && py >= 0
                        && (px as u32) < self.image.width()
                        && (py as u32) < self.image.height()
                    {
                        self.image.put_pixel(px as u32, py as u32, Luma([0]));
                    }
                }
            }
            x += 6;
        }
        self.y += self.line_height_for_scale(self.normal_scale);
    }

    fn draw_reverse_banner(&mut self, text: &str) {
        let banner_h = self.line_height_for_scale(self.normal_scale) + self.banner_padding_y.max(2);
        let top = self.y;
        let bottom = top + banner_h;
        for py in top..bottom {
            for px in self.left_margin..(self.left_margin + self.content_width) {
                if px >= 0
                    && py >= 0
                    && (px as u32) < self.image.width()
                    && (py as u32) < self.image.height()
                {
                    self.image.put_pixel(px as u32, py as u32, Luma([0]));
                }
            }
        }
        let text_y = top + (self.banner_padding_y / 2).max(1);
        let text_w = bitmap_text_width(text, self.normal_scale, self.letter_spacing);
        let text_x = self.left_margin + (self.content_width - text_w).max(0) / 2;
        draw_bitmap_text(
            &mut self.image,
            text,
            text_x,
            text_y,
            self.normal_scale,
            self.letter_spacing,
            255,
            self.header_bold,
            &[],
        );
        self.y += banner_h + 2;
    }

    fn add_spacer(&mut self, lines: i32) {
        self.y += self.line_height_for_scale(self.normal_scale) * lines.max(0);
    }

    fn into_cropped(self) -> GrayImage {
        let final_height = (self.y + (20.0_f32 * self.spacing_scale).round() as i32)
            .clamp(1, self.image.height() as i32) as u32;
        image::imageops::crop_imm(
            &self.image,
            0,
            0,
            self.physical_width.max(1) as u32,
            final_height,
        )
        .to_image()
    }
}

fn grayscale_to_raster_bytes(image: &GrayImage, threshold: u8) -> (u16, u16, Vec<u8>) {
    let width = image.width();
    let height = image.height();
    let width_bytes = width.div_ceil(8) as u16;
    let mut data = Vec::with_capacity(width_bytes as usize * height as usize);
    for y in 0..height {
        for bx in 0..width_bytes as u32 {
            let mut byte = 0u8;
            for bit in 0..8u32 {
                let x = bx * 8 + bit;
                if x >= width {
                    continue;
                }
                let luma = image.get_pixel(x, y).0[0];
                if luma < threshold {
                    byte |= 0x80 >> bit;
                }
            }
            data.push(byte);
        }
    }
    (width_bytes, height as u16, data)
}

const ESC_POS_RASTER_MAX_CHUNK_HEIGHT_DOTS: usize = 192;

fn raster_image_to_escpos_bytes(image: &GrayImage, cfg: &LayoutConfig) -> Vec<u8> {
    let threshold = cfg.raster_threshold.clamp(40, 240);
    let (width_bytes, height_dots, data) = grayscale_to_raster_bytes(image, threshold);
    let mut builder = EscPosBuilder::new().with_paper(cfg.paper_width);
    builder.init();
    if is_star_line_mode(cfg) {
        // Star printers require the Star-specific ESC * r raster protocol.
        // GS v 0 is NOT supported by Star mC-Print3 and similar models.
        builder.star_raster_image(width_bytes, height_dots, &data);
        builder.lf().lf().lf().lf().star_cut();
    } else {
        // Standard ESC/POS: chunk tall images into multiple GS v 0 commands
        // to stay within printer buffer limits.
        let row_bytes = width_bytes as usize;
        let total_rows = height_dots as usize;
        let chunk_height = ESC_POS_RASTER_MAX_CHUNK_HEIGHT_DOTS.max(1);
        for row_start in (0..total_rows).step_by(chunk_height) {
            let rows_in_chunk = (total_rows - row_start).min(chunk_height);
            let byte_start = row_start * row_bytes;
            let byte_end = byte_start + rows_in_chunk * row_bytes;
            builder.raster_image(
                width_bytes,
                rows_in_chunk as u16,
                &data[byte_start..byte_end],
            );
        }
        builder.feed(4).cut();
    }
    builder.build()
}

fn copy_gray_image(dst: &mut GrayImage, src: &GrayImage, offset_x: u32, offset_y: u32) {
    for y in 0..src.height() {
        for x in 0..src.width() {
            let target_x = offset_x + x;
            let target_y = offset_y + y;
            if target_x < dst.width() && target_y < dst.height() {
                let pixel = *src.get_pixel(x, y);
                dst.put_pixel(target_x, target_y, pixel);
            }
        }
    }
}

fn first_non_white_row(image: &GrayImage) -> Option<u32> {
    for y in 0..image.height() {
        for x in 0..image.width() {
            if image.get_pixel(x, y).0[0] < 250 {
                return Some(y);
            }
        }
    }
    None
}

fn trim_raster_body_top_margin(image: &GrayImage) -> GrayImage {
    let Some(first_dark_row) = first_non_white_row(image) else {
        return image.clone();
    };
    let crop_from = first_dark_row.saturating_sub(2);
    if crop_from == 0 {
        return image.clone();
    }
    image::imageops::crop_imm(
        image,
        0,
        crop_from,
        image.width(),
        image.height() - crop_from,
    )
    .to_image()
}

fn receipt_like_logo_top_padding(paper: PaperWidth) -> u32 {
    match paper {
        PaperWidth::Mm58 => 10,
        PaperWidth::Mm80 => 14,
        PaperWidth::Mm112 => 18,
    }
}

fn receipt_like_logo_gap(paper: PaperWidth) -> u32 {
    match paper {
        PaperWidth::Mm58 => 8,
        PaperWidth::Mm80 => 12,
        PaperWidth::Mm112 => 16,
    }
}

fn logo_fallback_warning(message: impl Into<String>) -> RenderWarning {
    RenderWarning {
        code: "logo_text_fallback".to_string(),
        message: message.into(),
    }
}

fn compose_receipt_like_logo_image(
    body: GrayImage,
    cfg: &LayoutConfig,
) -> (GrayImage, Vec<RenderWarning>) {
    if !cfg.show_logo {
        return (body, Vec::new());
    }

    if cfg
        .logo_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none()
    {
        return (
            body,
            vec![logo_fallback_warning(
                "Logo enabled but no logo source is configured; using text header fallback",
            )],
        );
    }

    let logo = match crate::print::load_receipt_like_logo_image(cfg) {
        Ok(Some(logo)) => logo,
        Ok(None) => {
            return (
                body,
                vec![logo_fallback_warning(
                    "Logo rendering was skipped; using text header fallback",
                )],
            )
        }
        Err(err) => {
            tracing::warn!(error = %err, "Receipt logo embed failed; keeping body-only raster output");
            return (
                body,
                vec![logo_fallback_warning(format!(
                    "Logo rendering failed; using text header fallback ({err})"
                ))],
            );
        }
    };

    let body = trim_raster_body_top_margin(&body);
    let top_padding = receipt_like_logo_top_padding(cfg.paper_width);
    let gap = receipt_like_logo_gap(cfg.paper_width);
    let total_height = top_padding + logo.height() + gap + body.height();
    let mut combined = GrayImage::from_pixel(body.width(), total_height, Luma([255]));
    let logo_x = ((combined.width() as i32 - logo.width() as i32) / 2).max(0) as u32;
    copy_gray_image(&mut combined, &logo, logo_x, top_padding);
    copy_gray_image(&mut combined, &body, 0, top_padding + logo.height() + gap);
    (combined, Vec::new())
}

fn finalize_raster_exact_bytes(
    body: GrayImage,
    cfg: &LayoutConfig,
    embed_logo: bool,
) -> (Vec<u8>, Vec<RenderWarning>) {
    let (composed, warnings) = if embed_logo {
        compose_receipt_like_logo_image(body, cfg)
    } else {
        (body, Vec::new())
    };
    (raster_image_to_escpos_bytes(&composed, cfg), warnings)
}

fn render_classic_customer_raster_exact_ttf(
    document: &ReceiptDocument,
    cfg: &LayoutConfig,
) -> Result<GrayImage, String> {
    let (doc, is_delivery_slip) = match document {
        ReceiptDocument::OrderReceipt(doc) => (doc, false),
        ReceiptDocument::DeliverySlip(doc) => (doc, true),
        _ => return Err("raster exact mode applies to customer receipts only".to_string()),
    };

    let lang = cfg.language.as_str();
    let comma = cfg.decimal_comma;
    let order_label_upper = receipt_label(lang, "Order").to_uppercase();
    let type_label = receipt_label(lang, "Type");
    let items_label_upper = receipt_label(lang, "ITEMS").to_uppercase();
    let order_type_display = translate_order_type(lang, &doc.order_type);
    let short_number = extract_short_order_number(&doc.order_number);
    let render_delivery_block = should_render_delivery_block(doc);
    let mut canvas = TtfReceiptComposer::try_new(cfg)?;
    let preset = canvas.preset;
    let cur = resolve_raster_currency_symbol(cfg, canvas.fonts);

    if let Some(info) = doc.platform_slip.as_ref() {
        draw_platform_slip_ttf(&mut canvas, doc, info, cfg, lang, &cur, comma);
        canvas.report_missing_glyphs("classic raster exact platform slip");
        return Ok(canvas.into_cropped());
    }

    canvas.draw_rule();
    if let Some(copy_label) = cfg
        .copy_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        canvas.draw_text_line(copy_label, BitmapAlign::Center, preset.section_style);
    }
    let primary_line = header_primary_line(cfg);
    if !primary_line.is_empty() {
        canvas.draw_text_line(primary_line, BitmapAlign::Center, preset.address_style);
    }
    canvas.draw_rule();
    if let Some(address) = cfg
        .store_address
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        for segment in split_address_segments(address) {
            canvas.draw_wrapped(&segment, BitmapAlign::Left, preset.contact_style);
        }
    }
    if let Some(phone) = cfg
        .store_phone
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let phone_label = receipt_label(lang, "Phone");
        canvas.draw_wrapped(
            &format!("{phone_label}: {phone}"),
            BitmapAlign::Left,
            preset.contact_style,
        );
    }
    let vat_val = cfg
        .vat_number
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let office_val = cfg
        .tax_office
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());

    let office_label = receipt_label(lang, "TAX_OFFICE");
    match (vat_val, office_val) {
        (Some(vat), Some(office)) => {
            canvas.draw_wrapped(
                &format!(
                    "{}   {office_label}: {office}",
                    receipt_vat_number(cfg, vat)
                ),
                BitmapAlign::Left,
                preset.contact_style,
            );
        }
        (Some(vat), None) => {
            canvas.draw_wrapped(
                &receipt_vat_number(cfg, vat),
                BitmapAlign::Left,
                preset.contact_style,
            );
        }
        (None, Some(office)) => {
            canvas.draw_wrapped(
                &format!("{office_label}: {office}"),
                BitmapAlign::Left,
                preset.contact_style,
            );
        }
        (None, None) => {}
    }
    canvas.draw_rule();

    let banner = format!("{order_label_upper} #{short_number}");
    canvas.draw_reverse_banner(&banner);
    // THE-434: the platform / test banner (e.g. «ΔΟΚΙΜΗ TEST · EFOOD #21 ·
    // ΑΝΤΙΚΑΤΑΒΟΛΗ 20.30») previously rendered only in the HTML preview —
    // the thermal paths, the ones that reach actual paper, never drew it.
    if let Some(status_label) = doc.status_label.as_deref().filter(|s| !s.is_empty()) {
        canvas.draw_text_line(
            &status_label_text(lang, status_label),
            BitmapAlign::Center,
            preset.section_style,
        );
    }
    let meta_line = format!(
        "{} | {}: {}",
        format_datetime_human(&doc.created_at, cfg.store_time_zone).replace(' ', " | "),
        type_label,
        order_type_display,
    );
    canvas.draw_text_line(&meta_line, BitmapAlign::Left, preset.meta_style);
    canvas.draw_rule();
    if let Some(comment) = platform_comment(doc, lang) {
        let start = canvas.y;
        draw_platform_comment_ttf(
            &mut canvas,
            &comment,
            lang,
            RasterTextStyle {
                weight: RasterTextWeight::Bold,
                ..preset.item_style
            },
        );
        canvas.draw_rule();
        let height = canvas.y - start;
        reserve_raster_comment_height(&mut canvas.image, height);
    }
    let kiosk_customer_lines = kiosk_customer_block_lines(doc, lang);
    let kiosk_covers_delivery = kiosk_block_covers_delivery(doc, lang);
    if !kiosk_customer_lines.is_empty() {
        for (label, value) in &kiosk_customer_lines {
            canvas.draw_pair(&format!("{label}:"), value, preset.contact_style);
        }
        canvas.draw_rule();
    }
    if is_delivery_slip && !kiosk_covers_delivery {
        for (label, value) in delivery_slip_info_lines(doc, lang) {
            canvas.draw_pair(&format!("{label}:"), &value, preset.contact_style);
        }
        canvas.draw_rule();
    } else if render_delivery_block && !kiosk_covers_delivery {
        canvas.draw_text_line(
            receipt_label(lang, "DELIVERY"),
            BitmapAlign::Left,
            preset.section_style,
        );
        canvas.draw_rule();
        for (label, value) in delivery_fields(doc, lang) {
            canvas.draw_pair(&format!("{label}:"), value, preset.contact_style);
        }
        canvas.draw_rule();
    } else if kiosk_customer_lines.is_empty() {
        let pickup_customer_lines = pickup_customer_block_lines(doc, lang);
        if !pickup_customer_lines.is_empty() {
            for (label, value) in pickup_customer_lines {
                canvas.draw_pair(&format!("{label}:"), value, preset.contact_style);
            }
            canvas.draw_rule();
        }
    }
    let order_notes = order_notes_after_platform_comment(doc, lang);
    // The kiosk slip prints this BELOW the items instead — see after the item
    // loop. The note is about the order the customer just read, not a preamble.
    if !doc.kiosk_slip {
        for note in &order_notes {
            canvas.draw_wrapped(
                &format!("_{}: {note}_", receipt_label(lang, "Note")),
                BitmapAlign::Left,
                preset.customization_style,
            );
        }
        if !order_notes.is_empty() {
            canvas.draw_rule();
        }
    }

    canvas.draw_text_line(&items_label_upper, BitmapAlign::Left, preset.section_style);
    canvas.draw_rule();
    for item in &doc.items {
        if let Some(cat_line) = category_line(lang, item) {
            canvas.draw_wrapped(
                &cat_line,
                BitmapAlign::Left,
                category_raster_style(preset.customization_style),
            );
        }
        canvas.draw_pair(
            &format!("{} x {}", qty(item.quantity), item.name),
            &receipt_item_amount(item, money_locale(item.total, comma)),
            preset.item_style,
        );
        let (with_items, without_items) = split_customizations(item);
        let ingredient_style = if doc.kiosk_slip {
            ingredient_raster_style(preset.customization_style)
        } else {
            preset.customization_style
        };
        let indent = ingredient_indent(doc.kiosk_slip);
        for customization in with_items {
            canvas.draw_wrapped(
                &format!(
                    "{indent}+ {}",
                    customization_display(lang, customization, !doc.kiosk_slip)
                ),
                BitmapAlign::Left,
                ingredient_style,
            );
        }
        if !without_items.is_empty() {
            canvas.draw_wrapped(
                &format!("  - {}", receipt_label(lang, "Without")),
                BitmapAlign::Left,
                preset.customization_style,
            );
            for customization in without_items {
                canvas.draw_wrapped(
                    &format!(
                        "    - {}",
                        customization_display(lang, customization, false)
                    ),
                    BitmapAlign::Left,
                    preset.customization_style,
                );
            }
        }
        if let Some(note) = item
            .note
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            canvas.draw_wrapped(
                &if doc.kiosk_slip {
                    format!("  {}", item_note_display(lang, note, true))
                } else {
                    format!("  _{}: {note}_", receipt_label(lang, "Note"))
                },
                BitmapAlign::Left,
                preset.customization_style,
            );
        }
    }
    canvas.draw_rule();

    if doc.kiosk_slip && !order_notes.is_empty() {
        for note in &order_notes {
            canvas.draw_wrapped(
                &kiosk_order_note_display(lang, note),
                BitmapAlign::Left,
                preset.customization_style,
            );
        }
        canvas.draw_rule();
    }

    let mut emphasized_total: Option<&TotalsLine> = None;
    for legend in &doc.vat_legend {
        canvas.draw_wrapped(legend, BitmapAlign::Left, preset.customization_style);
    }
    for total in &doc.totals {
        let raw_label = total_label_text(lang, total);
        let label = format!("{raw_label}:");
        if total.emphasize {
            if emphasized_total.is_none() {
                emphasized_total = Some(total);
            }
        } else {
            canvas.draw_pair(
                &label,
                &money_locale(total.amount, comma),
                preset.subtotal_style,
            );
        }
    }
    if let Some(total) = emphasized_total {
        let label = format!("{}:", total_label_text(lang, total));
        canvas.draw_rule();
        canvas.draw_pair(
            &label,
            &money_with_currency_locale(total.amount, &cur, comma),
            preset.total_style,
        );
        canvas.draw_rule();
    }

    if let Some(method_label) = method_only_payment_label(doc, lang) {
        canvas.add_gap(preset.small_gap);
        canvas.draw_text_line(&method_label, BitmapAlign::Center, preset.section_style);
    } else {
        for payment in &doc.payments {
            let pay_label = format!("{}:", receipt_label(lang, &payment.label));
            if payment_amount_unknown(payment) {
                canvas.add_gap(preset.small_gap);
                canvas.draw_text_line(&pay_label, BitmapAlign::Center, preset.section_style);
                continue;
            }
            let value = money_locale(payment.amount, comma);
            canvas.draw_pair(&pay_label, &value, preset.payment_style);
        }

        if let Some(masked) = doc
            .masked_card
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            canvas.draw_pair(receipt_label(lang, "Card"), masked, preset.payment_style);
        }
    }

    if let Some(footer) = cfg
        .footer_text
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        canvas.draw_rule();
        let footer_key = if footer == "Thank you" {
            "Thank you preference"
        } else {
            footer
        };
        let translated = receipt_label(lang, footer_key);
        canvas.add_gap(preset.medium_gap);
        canvas.draw_text_line(
            &"*".repeat(preset.short_star_count),
            BitmapAlign::Center,
            preset.footer_star_style,
        );
        canvas.add_gap(preset.small_gap);
        canvas.draw_wrapped(
            receipt_label(lang, "NOT A FISCAL RECEIPT"),
            BitmapAlign::Center,
            preset.footer_star_style,
        );
        canvas.draw_wrapped(translated, BitmapAlign::Center, preset.footer_text_style);
        canvas.add_gap(preset.medium_gap);
        canvas.draw_text_line(
            &"*".repeat(canvas.stars_for_width(preset.footer_star_style)),
            BitmapAlign::Center,
            preset.footer_star_style,
        );
    } else {
        canvas.draw_wrapped(
            receipt_label(lang, "NOT A FISCAL RECEIPT"),
            BitmapAlign::Center,
            preset.footer_star_style,
        );
    }

    canvas.report_missing_glyphs("classic raster exact body");

    Ok(canvas.into_cropped())
}

fn render_classic_customer_raster_exact_bitmap(
    document: &ReceiptDocument,
    cfg: &LayoutConfig,
) -> Result<GrayImage, String> {
    let (doc, is_delivery_slip) = match document {
        ReceiptDocument::OrderReceipt(doc) => (doc, false),
        ReceiptDocument::DeliverySlip(doc) => (doc, true),
        _ => return Err("raster exact mode applies to customer receipts only".to_string()),
    };

    let lang = cfg.language.as_str();
    let comma = cfg.decimal_comma;
    let order_label_upper = receipt_label(lang, "Order").to_uppercase();
    let type_label = receipt_label(lang, "Type");
    let items_label_upper = receipt_label(lang, "ITEMS").to_ascii_uppercase();
    let order_type_display = translate_order_type(lang, &doc.order_type);
    let short_number = extract_short_order_number(&doc.order_number);
    let render_delivery_block = should_render_delivery_block(doc);
    // An unknown unit prints no symbol: never a hard-coded euro (13/10/2026).
    let cur = cfg.currency_symbol.clone();

    let mut canvas = BitmapReceiptComposer::new(cfg);
    canvas.draw_rule();
    if let Some(copy_label) = cfg
        .copy_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        canvas.draw_text_line(
            copy_label,
            BitmapAlign::Center,
            canvas.header_bold,
            canvas.normal_scale,
            0,
        );
    }
    let primary_line = header_primary_line(cfg);
    if !primary_line.is_empty() {
        canvas.draw_text_line(
            primary_line,
            BitmapAlign::Center,
            canvas.header_bold,
            canvas.normal_scale,
            0,
        );
    }
    canvas.draw_rule();
    if let Some(address) = cfg
        .store_address
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        for segment in split_address_segments(address) {
            canvas.draw_left_wrapped_body(&segment, false, canvas.normal_scale);
        }
    }
    if let Some(phone) = cfg
        .store_phone
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let phone_label = receipt_label(lang, "Phone");
        canvas.draw_left_wrapped(
            &format!("{phone_label}: {phone}"),
            false,
            canvas.normal_scale,
        );
    }
    let vat_val = cfg
        .vat_number
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let office_val = cfg
        .tax_office
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());

    let office_label = receipt_label(lang, "TAX_OFFICE");
    match (vat_val, office_val) {
        (Some(vat), Some(office)) => {
            canvas.draw_left_wrapped(
                &format!(
                    "{}   {office_label}: {office}",
                    receipt_vat_number(cfg, vat)
                ),
                false,
                canvas.normal_scale,
            );
        }
        (Some(vat), None) => {
            canvas.draw_left_wrapped(&receipt_vat_number(cfg, vat), false, canvas.normal_scale);
        }
        (None, Some(office)) => {
            canvas.draw_left_wrapped(
                &format!("{office_label}: {office}"),
                false,
                canvas.normal_scale,
            );
        }
        (None, None) => {}
    }
    canvas.draw_rule();

    let banner = format!("{order_label_upper} #{short_number}");
    canvas.draw_reverse_banner(&banner);
    // THE-434: the platform / test banner (e.g. «ΔΟΚΙΜΗ TEST · EFOOD #21 ·
    // ΑΝΤΙΚΑΤΑΒΟΛΗ 20.30») previously rendered only in the HTML preview —
    // the thermal paths, the ones that reach actual paper, never drew it.
    if let Some(status_label) = doc.status_label.as_deref().filter(|s| !s.is_empty()) {
        canvas.draw_body_text_line(
            &status_label_text(lang, status_label),
            BitmapAlign::Center,
            true,
            canvas.normal_scale,
            0,
        );
    }
    let meta_line = format!(
        "{} | {}: {}",
        format_datetime_human(&doc.created_at, cfg.store_time_zone).replace(' ', " | "),
        type_label,
        order_type_display,
    );
    canvas.draw_body_text_line(&meta_line, BitmapAlign::Left, false, canvas.normal_scale, 0);
    canvas.draw_rule();
    if let Some(comment) = platform_comment(doc, lang) {
        let scale = canvas.normal_scale;
        let start = canvas.y;
        canvas.draw_left_wrapped_body(receipt_label(lang, "Comments:"), true, scale);
        for line in capped_platform_comment_lines(
            &comment,
            canvas.chars_per_line(),
            |text| text.chars().count(),
            "...",
        ) {
            canvas.draw_body_text_line(&line, BitmapAlign::Left, true, scale, 0);
        }
        canvas.draw_rule();
        let height = canvas.y - start;
        reserve_raster_comment_height(&mut canvas.image, height);
    }
    let kiosk_customer_lines = kiosk_customer_block_lines(doc, lang);
    let kiosk_covers_delivery = kiosk_block_covers_delivery(doc, lang);
    if !kiosk_customer_lines.is_empty() {
        for (label, value) in &kiosk_customer_lines {
            canvas.draw_pair_body(&format!("{label}:"), value, false, canvas.normal_scale);
        }
        canvas.draw_rule();
    }
    if (is_delivery_slip
        || (uses_wolt_contact_fields(doc) && doc.order_type.eq_ignore_ascii_case("delivery")))
        && !kiosk_covers_delivery
    {
        for (label, value) in delivery_slip_info_lines(doc, lang) {
            canvas.draw_pair_body(&format!("{label}:"), &value, false, canvas.normal_scale);
        }
        canvas.draw_rule();
    } else if render_delivery_block && !kiosk_covers_delivery {
        canvas.draw_text_line(
            receipt_label(lang, "DELIVERY"),
            BitmapAlign::Left,
            canvas.header_bold,
            canvas.normal_scale,
            0,
        );
        canvas.draw_rule();
        for (label, value) in delivery_fields(doc, lang) {
            canvas.draw_pair_body(&format!("{label}:"), value, false, canvas.normal_scale);
        }
        canvas.draw_rule();
    } else if kiosk_customer_lines.is_empty() {
        let pickup_customer_lines = pickup_customer_block_lines(doc, lang);
        if !pickup_customer_lines.is_empty() {
            for (label, value) in pickup_customer_lines {
                canvas.draw_pair_body(&format!("{label}:"), value, false, canvas.normal_scale);
            }
            canvas.draw_rule();
        }
    }
    let order_notes = order_notes_after_platform_comment(doc, lang);
    // See the TTF path: the kiosk slip prints this below the items.
    if !doc.kiosk_slip {
        for note in &order_notes {
            canvas.draw_left_wrapped_body(
                &format!("_{}: {note}_", receipt_label(lang, "Note")),
                false,
                canvas.normal_scale,
            );
        }
        if !order_notes.is_empty() {
            canvas.draw_rule();
        }
    }

    canvas.draw_text_line(
        &items_label_upper,
        BitmapAlign::Left,
        canvas.header_bold,
        canvas.normal_scale,
        0,
    );
    canvas.draw_rule();
    for item in &doc.items {
        if let Some(cat_line) = category_line(lang, item) {
            canvas.draw_left_wrapped(&cat_line, true, canvas.normal_scale);
        }
        canvas.draw_pair_body(
            &format!("{} x {}", qty(item.quantity), item.name),
            &receipt_item_amount(item, money_locale(item.total, comma)),
            false,
            canvas.normal_scale,
        );
        let (with_items, without_items) = split_customizations(item);
        // One bitmap step under the item/category text, and a deeper indent.
        let ingredient_scale = if doc.kiosk_slip {
            canvas.normal_scale.saturating_sub(1).max(1)
        } else {
            canvas.normal_scale
        };
        let indent = ingredient_indent(doc.kiosk_slip);
        for customization in with_items {
            canvas.draw_left_wrapped_body(
                &format!(
                    "{indent}+ {}",
                    customization_display(lang, customization, !doc.kiosk_slip)
                ),
                false,
                ingredient_scale,
            );
        }
        if !without_items.is_empty() {
            canvas.draw_left_wrapped_body(
                &format!("  - {}", receipt_label(lang, "Without")),
                false,
                canvas.normal_scale,
            );
            for customization in without_items {
                canvas.draw_left_wrapped_body(
                    &format!(
                        "    - {}",
                        customization_display(lang, customization, false)
                    ),
                    false,
                    canvas.normal_scale,
                );
            }
        }
        if let Some(note) = item
            .note
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            canvas.draw_left_wrapped_body(
                &if doc.kiosk_slip {
                    format!("  {}", item_note_display(lang, note, true))
                } else {
                    format!("  _{}: {note}_", receipt_label(lang, "Note"))
                },
                false,
                canvas.normal_scale,
            );
        }
    }
    canvas.draw_rule();

    if doc.kiosk_slip && !order_notes.is_empty() {
        for note in &order_notes {
            canvas.draw_left_wrapped_body(
                &kiosk_order_note_display(lang, note),
                false,
                canvas.normal_scale,
            );
        }
        canvas.draw_rule();
    }

    for legend in &doc.vat_legend {
        canvas.draw_left_wrapped(legend, false, canvas.normal_scale);
    }
    for total in &doc.totals {
        let raw_label = total_label_text(lang, total);
        let label = format!("{raw_label}:");
        if total.emphasize {
            canvas.draw_rule();
            canvas.draw_pair(
                &label,
                &money_with_currency_locale(total.amount, &cur, comma),
                true,
                canvas.large_scale,
            );
            canvas.draw_rule();
        } else {
            canvas.draw_pair_body(
                &label,
                &money_locale(total.amount, comma),
                false,
                canvas.normal_scale,
            );
        }
    }

    if let Some(method_label) = method_only_payment_label(doc, lang) {
        canvas.add_spacer(1);
        canvas.draw_text_line(
            &method_label,
            BitmapAlign::Center,
            canvas.header_bold,
            canvas.normal_scale,
            0,
        );
    } else {
        for payment in &doc.payments {
            let pay_label = format!("{}:", receipt_label(lang, &payment.label));
            if payment_amount_unknown(payment) {
                canvas.add_spacer(1);
                canvas.draw_text_line(
                    &pay_label,
                    BitmapAlign::Center,
                    canvas.header_bold,
                    canvas.normal_scale,
                    0,
                );
                continue;
            }
            let value = money_locale(payment.amount, comma);
            canvas.draw_pair_body(&pay_label, &value, false, canvas.normal_scale);
        }

        if let Some(masked) = doc
            .masked_card
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            canvas.draw_pair_body(
                receipt_label(lang, "Card"),
                masked,
                false,
                canvas.normal_scale,
            );
        }
    }

    if let Some(footer) = cfg
        .footer_text
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        canvas.draw_rule();
        let footer_key = if footer == "Thank you" {
            "Thank you preference"
        } else {
            footer
        };
        let translated = receipt_label(lang, footer_key);
        canvas.add_spacer(1);
        canvas.draw_text_line(
            &"*".repeat(14),
            BitmapAlign::Center,
            false,
            canvas.normal_scale,
            0,
        );
        canvas.add_spacer(1);
        for line in wrap(
            receipt_label(lang, "NOT A FISCAL RECEIPT"),
            canvas.chars_per_line(),
        ) {
            canvas.draw_text_line(&line, BitmapAlign::Center, false, canvas.normal_scale, 0);
        }
        let footer_width = canvas.chars_per_line().saturating_sub(2).max(12);
        for line in wrap(translated, footer_width) {
            canvas.draw_body_text_line(&line, BitmapAlign::Center, false, canvas.large_scale, 0);
        }
        canvas.draw_text_line(
            &"*".repeat(canvas.chars_per_line().max(24)),
            BitmapAlign::Center,
            false,
            canvas.normal_scale,
            0,
        );
    } else {
        for line in wrap(
            receipt_label(lang, "NOT A FISCAL RECEIPT"),
            canvas.chars_per_line(),
        ) {
            canvas.draw_text_line(&line, BitmapAlign::Center, false, canvas.normal_scale, 0);
        }
    }

    Ok(canvas.into_cropped())
}

fn render_classic_customer_raster_exact(
    document: &ReceiptDocument,
    cfg: &LayoutConfig,
) -> Result<(Vec<u8>, Vec<RenderWarning>), String> {
    match render_classic_customer_raster_exact_ttf(document, cfg) {
        Ok(image) => Ok(finalize_raster_exact_bytes(image, cfg, true)),
        Err(err) => {
            tracing::warn!(error = %err, "Raster exact TTF render failed; using bitmap fallback");
            let image = render_classic_customer_raster_exact_bitmap(document, cfg)?;
            Ok(finalize_raster_exact_bytes(image, cfg, true))
        }
    }
}

fn emit_raster_common_header(
    canvas: &mut TtfReceiptComposer,
    cfg: &LayoutConfig,
    lang: &str,
    preset: RasterExactPreset,
) {
    canvas.draw_rule();
    if let Some(copy_label) = cfg
        .copy_label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        canvas.draw_text_line(copy_label, BitmapAlign::Center, preset.section_style);
    }
    let primary_line = header_primary_line(cfg);
    if !primary_line.is_empty() {
        canvas.draw_text_line(primary_line, BitmapAlign::Center, preset.address_style);
    }
    canvas.draw_rule();
    if let Some(address) = cfg
        .store_address
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        for segment in split_address_segments(address) {
            canvas.draw_wrapped(&segment, BitmapAlign::Left, preset.contact_style);
        }
    }
    if let Some(phone) = cfg
        .store_phone
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let phone_label = receipt_label(lang, "Phone");
        canvas.draw_wrapped(
            &format!("{phone_label}: {phone}"),
            BitmapAlign::Left,
            preset.contact_style,
        );
    }
    let vat_val = cfg
        .vat_number
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let office_val = cfg
        .tax_office
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let vat_label = receipt_label(lang, "VAT");
    let office_label = receipt_label(lang, "TAX_OFFICE");
    match (vat_val, office_val) {
        (Some(vat), Some(office)) => {
            canvas.draw_wrapped(
                &format!("{vat_label}: {vat}   {office_label}: {office}"),
                BitmapAlign::Left,
                preset.contact_style,
            );
        }
        (Some(vat), None) => {
            canvas.draw_wrapped(
                &format!("{vat_label}: {vat}"),
                BitmapAlign::Left,
                preset.contact_style,
            );
        }
        (None, Some(office)) => {
            canvas.draw_wrapped(
                &format!("{office_label}: {office}"),
                BitmapAlign::Left,
                preset.contact_style,
            );
        }
        (None, None) => {}
    }
    canvas.draw_rule();
}

fn emit_raster_common_footer(
    canvas: &mut TtfReceiptComposer,
    cfg: &LayoutConfig,
    lang: &str,
    preset: RasterExactPreset,
) {
    if let Some(footer) = cfg
        .footer_text
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        canvas.draw_rule();
        let footer_key = if footer == "Thank you" {
            "Thank you preference"
        } else {
            footer
        };
        let translated = receipt_label(lang, footer_key);
        canvas.add_gap(preset.medium_gap);
        canvas.draw_text_line(
            &"*".repeat(preset.short_star_count),
            BitmapAlign::Center,
            preset.footer_star_style,
        );
        canvas.add_gap(preset.small_gap);
        canvas.draw_wrapped(translated, BitmapAlign::Center, preset.footer_text_style);
        canvas.add_gap(preset.medium_gap);
        canvas.draw_text_line(
            &"*".repeat(canvas.stars_for_width(preset.footer_star_style)),
            BitmapAlign::Center,
            preset.footer_star_style,
        );
    }
}

fn draw_gift_close_rows(
    canvas: &mut TtfReceiptComposer,
    preset: RasterExactPreset,
    rows: Vec<GiftCloseRow>,
    lang: &str,
) {
    for row in rows {
        if row.rule_before {
            canvas.draw_rule();
        }
        let style = if row.emphasize {
            preset.total_style
        } else {
            preset.item_style
        };
        canvas.draw_pair(
            &format!("{}:", receipt_label(lang, row.label_key)),
            &row.value,
            style,
        );
    }
}

/// "Gift card drawer closes (confirmed)" section of a Z report: one block per
/// confirmed original. Draws nothing for an ordinary Z report.
fn draw_z_report_gift_close_section(
    canvas: &mut TtfReceiptComposer,
    preset: RasterExactPreset,
    doc: &ZReportDoc,
    lang: &str,
    comma: bool,
    zone: Option<chrono_tz::Tz>,
) {
    if doc.gift_close_lines.is_empty() {
        return;
    }
    canvas.draw_rule();
    canvas.draw_wrapped(
        receipt_label(lang, "Gift card drawer closes (confirmed)"),
        BitmapAlign::Left,
        preset.section_style,
    );
    for (index, line) in doc.gift_close_lines.iter().enumerate() {
        if index > 0 {
            canvas.draw_rule();
        }
        if let Some(staff_name) = gift_close_staff_name(line) {
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Staff")),
                staff_name,
                preset.item_style,
            );
        }
        draw_gift_close_rows(canvas, preset, gift_close_rows(line, comma, zone), lang);
    }
}

fn render_classic_non_customer_raster_exact_ttf(
    document: &ReceiptDocument,
    cfg: &LayoutConfig,
) -> Result<GrayImage, String> {
    let lang = cfg.language.as_str();
    let comma = cfg.decimal_comma;
    let mut canvas = TtfReceiptComposer::try_new(cfg)?;
    let preset = canvas.preset;
    let cur = resolve_raster_currency_symbol(cfg, canvas.fonts);

    if !matches!(
        document,
        ReceiptDocument::RepairIntake(_)
            | ReceiptDocument::RepairLabel(_)
            | ReceiptDocument::SaleInvoice(_)
    ) {
        emit_raster_common_header(&mut canvas, cfg, lang, preset);
    }

    match document {
        ReceiptDocument::RepairIntake(doc) => {
            let label = |key: &str| format!("{}:", receipt_label(lang, key));
            canvas.draw_wrapped_reverse_banner(receipt_label(lang, "NOT A FISCAL RECEIPT"));
            canvas.draw_wrapped(
                receipt_label(lang, "REPAIR INTAKE"),
                BitmapAlign::Center,
                preset.section_style,
            );
            canvas.draw_pair(&label("Repair"), &doc.repair_number, preset.meta_style);
            if let Some(value) = doc
                .customer_display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                canvas.draw_pair(&label("Customer"), value, preset.meta_style);
            }
            canvas.draw_pair(&label("Device"), &doc.safe_device_label, preset.meta_style);
            if let Some(value) = doc
                .masked_identifier
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                canvas.draw_pair(&label("Identifier"), value, preset.meta_style);
            }
            canvas.draw_pair(
                &label("Received on"),
                &format_datetime_human(&doc.received_at, cfg.store_time_zone),
                preset.meta_style,
            );
            if let Some(value) = doc
                .due_at
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                canvas.draw_pair(
                    &label("Due"),
                    &format_datetime_human(value, cfg.store_time_zone),
                    preset.meta_style,
                );
            }
            canvas.draw_pair(&label("Branch"), &doc.branch_name, preset.meta_style);
            if let Some(value) = doc
                .branch_contact
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                canvas.draw_pair(&label("Contact"), value, preset.meta_style);
            }
            canvas.draw_rule();
            canvas.draw_wrapped(
                &format!("REPAIR-ID: {}", doc.repair_id),
                BitmapAlign::Center,
                preset.section_style,
            );
            canvas.draw_repair_barcode(&doc.repair_id)?;
        }
        ReceiptDocument::RepairLabel(doc) => {
            canvas.draw_wrapped_reverse_banner(receipt_label(lang, "NOT A FISCAL RECEIPT"));
            canvas.draw_text_line(
                &doc.repair_number,
                BitmapAlign::Center,
                preset.section_style,
            );
            canvas.draw_wrapped(
                &doc.safe_device_label,
                BitmapAlign::Center,
                preset.meta_style,
            );
            if let Some(value) = doc
                .masked_identifier
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                canvas.draw_wrapped(value, BitmapAlign::Center, preset.meta_style);
            }
            canvas.draw_wrapped(
                &format!("REPAIR-ID: {}", doc.repair_id),
                BitmapAlign::Center,
                preset.section_style,
            );
            canvas.draw_repair_barcode(&doc.repair_id)?;
        }
        ReceiptDocument::SaleInvoice(doc) => {
            for row in &doc.rows {
                match row {
                    SaleInvoiceRow::Title { text } => {
                        canvas.draw_wrapped(text, BitmapAlign::Center, preset.total_style)
                    }
                    SaleInvoiceRow::Center { text, bold } => canvas.draw_wrapped(
                        text,
                        BitmapAlign::Center,
                        if *bold {
                            preset.section_style
                        } else {
                            preset.meta_style
                        },
                    ),
                    SaleInvoiceRow::Text { text, bold } => canvas.draw_wrapped(
                        text,
                        BitmapAlign::Left,
                        if *bold {
                            preset.section_style
                        } else {
                            preset.item_style
                        },
                    ),
                    SaleInvoiceRow::Pair { label, value, bold } => canvas.draw_pair(
                        label,
                        value,
                        if *bold {
                            preset.section_style
                        } else {
                            preset.item_style
                        },
                    ),
                    SaleInvoiceRow::Rule => canvas.draw_rule(),
                }
            }
        }
        ReceiptDocument::KitchenTicket(doc) => {
            let title = receipt_label(lang, "KITCHEN TICKET").to_uppercase();
            canvas.draw_reverse_banner(&title);
            let order_type_display = translate_order_type(lang, &doc.order_type);
            canvas.draw_text_line(
                &format!("{} #{}", receipt_label(lang, "Order"), doc.order_number),
                BitmapAlign::Left,
                preset.meta_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Type")),
                &order_type_display,
                preset.meta_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Date")),
                &format_datetime_human(&doc.created_at, cfg.store_time_zone),
                preset.meta_style,
            );
            if let Some(table) = doc
                .table_number
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, "Table")),
                    table,
                    preset.meta_style,
                );
            }
            if let Some(customer) = doc
                .customer_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, "Customer")),
                    customer,
                    preset.meta_style,
                );
            }
            if let Some(phone) = doc
                .customer_phone
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, "Phone")),
                    phone,
                    preset.meta_style,
                );
            }
            if doc.preserve_box_customer_notes {
                for line in doc
                    .special_instructions
                    .as_deref()
                    .unwrap_or_default()
                    .lines()
                {
                    canvas.draw_wrapped(line, BitmapAlign::Left, preset.meta_style);
                }
            }
            canvas.draw_rule();
            canvas.draw_text_line(
                &receipt_label(lang, "ITEMS").to_uppercase(),
                BitmapAlign::Left,
                preset.section_style,
            );
            canvas.draw_rule();
            if doc.items.is_empty() {
                canvas.draw_text_line(
                    receipt_label(lang, "No items"),
                    BitmapAlign::Left,
                    preset.item_style,
                );
            } else {
                for item in &doc.items {
                    if let Some(cat_line) = category_line(lang, item) {
                        canvas.draw_wrapped(
                            &cat_line,
                            BitmapAlign::Left,
                            category_raster_style(preset.customization_style),
                        );
                    }
                    canvas.draw_pair(
                        &format!("{} x {}", qty(item.quantity), item.name),
                        &receipt_item_amount(item, money_locale(item.total, comma)),
                        preset.item_style,
                    );
                    let (with_items, without_items) = split_customizations(item);
                    for customization in with_items {
                        canvas.draw_wrapped(
                            &format!("  + {}", customization_display(lang, customization, true)),
                            BitmapAlign::Left,
                            preset.customization_style,
                        );
                    }
                    if !without_items.is_empty() {
                        canvas.draw_wrapped(
                            &format!("  - {}", receipt_label(lang, "Without")),
                            BitmapAlign::Left,
                            preset.customization_style,
                        );
                        for customization in without_items {
                            canvas.draw_wrapped(
                                &format!(
                                    "    - {}",
                                    customization_display(lang, customization, false)
                                ),
                                BitmapAlign::Left,
                                preset.customization_style,
                            );
                        }
                    }
                    if let Some(note) = item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        canvas.draw_wrapped(
                            &format!("  _{}: {note}_", receipt_label(lang, "Note")),
                            BitmapAlign::Left,
                            preset.customization_style,
                        );
                    }
                }
            }
        }
        ReceiptDocument::ShiftCheckout(doc) => {
            canvas.draw_reverse_banner(receipt_label(lang, "SHIFT CHECKOUT"));
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Staff")),
                &doc.staff_name,
                preset.meta_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Role")),
                &receipt_role_text(lang, &doc.role_type),
                preset.meta_style,
            );
            if !should_render_minimal_shift_checkout(doc) {
                // Founder, 23/11/2026 («το row του νομίσματος δε χρειάζεται»):
                // no currency row here. On this slip every amount carries its
                // own currency sign. The plain-text and HTML renderings print
                // bare numbers, so there the row stays as their one unit.
                if let Some(terminal_name) = non_empty_receipt_value(&doc.terminal_name) {
                    canvas.draw_pair(
                        &format!("{}:", receipt_label(lang, "Terminal")),
                        terminal_name,
                        preset.meta_style,
                    );
                }
            }
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Check-in")),
                &format_datetime_human(&doc.check_in, cfg.store_time_zone),
                preset.meta_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Check-out")),
                &format_datetime_human(&doc.check_out, cfg.store_time_zone),
                preset.meta_style,
            );
            if !should_render_minimal_shift_checkout(doc) {
                canvas.draw_rule();
                if should_render_shift_checkout_driver_summary(doc) {
                    for row in driver_checkout_rows(&shift_checkout_driver_figures(doc)) {
                        if row.label_key == "Tips kept" && !doc.driver_kept_tip_lines.is_empty() {
                            canvas.draw_wrapped(
                                receipt_label(lang, "Tips kept"),
                                BitmapAlign::Left,
                                preset.section_style,
                            );
                            for line in &doc.driver_kept_tip_lines {
                                canvas.draw_pair(
                                    &driver_kept_tip_label(lang, line),
                                    &money_with_currency_locale(line.amount, &cur, comma),
                                    preset.item_style,
                                );
                            }
                            canvas.draw_pair(
                                &format!("{}:", receipt_label(lang, "TOTAL")),
                                &row.format(|amount| {
                                    money_with_currency_locale(amount, &cur, comma)
                                }),
                                preset.item_style,
                            );
                            continue;
                        }
                        canvas.draw_pair(
                            &row.label_with_colon(lang),
                            &row.format(|amount| money_with_currency_locale(amount, &cur, comma)),
                            match row.strength {
                                RowStrength::Plain => preset.item_style,
                                RowStrength::Strong => preset.section_style,
                                RowStrength::Total => preset.total_style,
                            },
                        );
                    }

                    if !doc.driver_deliveries.is_empty() {
                        canvas.draw_rule();
                        canvas.draw_text_line(
                            receipt_label(lang, "DRIVER DELIVERIES"),
                            BitmapAlign::Left,
                            preset.section_style,
                        );
                        canvas.draw_rule();
                        for line in &doc.driver_deliveries {
                            let label = driver_delivery_label(line);
                            let amount = money_with_currency_locale(line.total_amount, &cur, comma);
                            canvas.draw_driver_delivery_pair(
                                &label,
                                &amount,
                                &line.payment_method,
                                preset.item_style,
                            );
                        }
                    }
                } else {
                    for (label, amount) in
                        waiter_checkout_tip_rows(lang, doc.waiter_kept_tips.as_ref())
                    {
                        canvas.draw_pair(
                            &label,
                            &money_with_currency_locale(amount, &cur, comma),
                            preset.item_style,
                        );
                    }
                    for row in shift_checkout_summary_rows(doc) {
                        canvas.draw_pair(
                            &format!("{}:", receipt_label(lang, row.label_key)),
                            &row.format(|amount| money_with_currency_locale(amount, &cur, comma)),
                            preset.item_style,
                        );
                    }
                    if let Some(gift_close) = doc.gift_close.as_ref() {
                        draw_gift_close_rows(
                            &mut canvas,
                            preset,
                            gift_close_rows(gift_close, comma, cfg.store_time_zone),
                            lang,
                        );
                    } else {
                        for row in shift_checkout_drawer_rows(doc) {
                            canvas.draw_pair(
                                &format!("{}:", receipt_label(lang, row.label_key)),
                                &row.format(|amount| {
                                    money_with_currency_locale(amount, &cur, comma)
                                }),
                                preset.item_style,
                            );
                        }
                        if let Some(expected) = doc.expected_amount {
                            canvas.draw_rule();
                            canvas.draw_pair(
                                &format!("{}:", receipt_label(lang, "Expected In Drawer")),
                                &money_with_currency_locale(expected, &cur, comma),
                                preset.total_style,
                            );
                        }
                    }
                    if should_render_shift_checkout_cashier_summary(doc) {
                        if !doc.staff_payout_lines.is_empty() {
                            canvas.draw_rule();
                            canvas.draw_text_line(
                                receipt_label(lang, "STAFF PAYOUTS"),
                                BitmapAlign::Left,
                                preset.section_style,
                            );
                            canvas.draw_rule();
                            for payout in &doc.staff_payout_lines {
                                let role_label = receipt_role_text(lang, &payout.role_type);
                                let label = format!("{} ({})", payout.staff_name, role_label);
                                canvas.draw_pair(
                                    &label,
                                    &format!(
                                        "-{}",
                                        money_with_currency_locale(payout.amount, &cur, comma)
                                    ),
                                    preset.item_style,
                                );
                            }
                        }
                        if !doc.expense_lines.is_empty() {
                            canvas.draw_rule();
                            canvas.draw_text_line(
                                receipt_label(lang, "EXPENSES"),
                                BitmapAlign::Left,
                                preset.section_style,
                            );
                            canvas.draw_rule();
                            for expense in &doc.expense_lines {
                                canvas.draw_pair(
                                    &format!("{}:", z_report_expense_reason(lang, &expense.reason)),
                                    &format!(
                                        "-{}",
                                        money_with_currency_locale(expense.amount, &cur, comma)
                                    ),
                                    preset.item_style,
                                );
                            }
                            canvas.draw_pair(
                                &format!("{}:", receipt_label(lang, "Total Expenses")),
                                &format!(
                                    "-{}",
                                    money_with_currency_locale(doc.total_expenses, &cur, comma)
                                ),
                                preset.subtotal_style,
                            );
                        }
                    }
                }
                if let Some(tips_received) = shift_checkout_tips_row(doc) {
                    canvas.draw_pair(
                        &format!("{}:", receipt_label(lang, "Tips Received")),
                        &money_with_currency_locale(tips_received, &cur, comma),
                        preset.item_style,
                    );
                }
            }
        }
        ReceiptDocument::ZReport(doc) => {
            let sections = z_report_sections(doc);
            let visible_staff = z_report_visible_staff(doc);
            canvas.draw_reverse_banner(receipt_label(lang, "Z REPORT"));
            if doc.pending_upload {
                canvas.draw_wrapped(
                    receipt_label(lang, Z_PENDING_UPLOAD_LABEL),
                    BitmapAlign::Center,
                    preset.section_style,
                );
            }
            canvas.draw_pair(
                receipt_label(lang, "Currency"),
                cfg.currency_symbol.trim(),
                preset.meta_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Date")),
                &doc.report_date,
                preset.meta_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Generated")),
                &format_datetime_human(&doc.generated_at, cfg.store_time_zone),
                preset.meta_style,
            );
            if let Some((label, value)) = z_report_shift_line(doc, lang) {
                canvas.draw_pair(&format!("{label}:"), &value, preset.meta_style);
            }
            for line in z_report_late_line(doc, lang)
                .into_iter()
                .chain(repair_checked_line(doc, lang))
            {
                canvas.draw_wrapped(&line, BitmapAlign::Left, preset.meta_style);
            }
            if let Some(terminal_name) = non_empty_receipt_value(&doc.terminal_name) {
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, "Terminal")),
                    terminal_name,
                    preset.meta_style,
                );
            }
            canvas.draw_rule();
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Orders")),
                &doc.total_orders.to_string(),
                preset.item_style,
            );
            // Gross - deductions = Net, then "Of which VAT" and tips
            // (`z_report_sales_lines`; founder, 13 and 14/10/2026).
            for (label_key, amount, sign) in z_report_sales_lines(doc) {
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, label_key)),
                    &format_z_sales_amount(amount, sign, |value| {
                        money_with_currency_locale(value, &cur, comma)
                    }),
                    preset.item_style,
                );
            }
            for (label, amount) in
                z_report_vat_lines(doc, lang, |v| money_with_currency_locale(v, &cur, comma))
            {
                canvas.draw_pair(&label, &amount, preset.item_style);
            }
            for (label, amount) in z_report_payment_display_rows(doc, lang) {
                canvas.draw_pair(
                    &format!("{label}:"),
                    &money_with_currency_locale(amount, &cur, comma),
                    preset.item_style,
                );
            }
            // Name the payment-level total. Gross/Net above are ORDER money;
            // Cash/Card/Platform are COLLECTED money, and this is their sum.
            // Two similar numbers with no label is how a €531 gap went unread.
            if let Some(collected) = z_report_collected(doc) {
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, "Collected")),
                    &money_with_currency_locale(collected, &cur, comma),
                    preset.item_style,
                );
            }
            let order_type_rows = z_report_order_type_rows(doc);
            if !order_type_rows.is_empty() {
                canvas.draw_rule();
                canvas.draw_text_line(
                    receipt_label(lang, "ORDER BREAKDOWN"),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                for (label, count, amount) in order_type_rows {
                    canvas.draw_pair(
                        &format!("{} ({count})", receipt_label(lang, label)),
                        &money_with_currency_locale(amount, &cur, comma),
                        preset.item_style,
                    );
                }
            }
            // --- Staff details ---
            if !visible_staff.is_empty() {
                canvas.draw_rule();
                canvas.draw_text_line(
                    receipt_label(lang, "STAFF"),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                for staff in &visible_staff {
                    let role_label = receipt_role_text(lang, &staff.role);
                    canvas.draw_text_line(
                        &format!("{} ({})", staff.name, role_label),
                        BitmapAlign::Left,
                        preset.section_style,
                    );
                    let ci_display = staff
                        .check_in
                        .as_deref()
                        .and_then(|value| format_time_hm(value, cfg.store_time_zone))
                        .unwrap_or_else(|| "--:--".to_string());
                    let co_display = staff
                        .check_out
                        .as_deref()
                        .and_then(|value| format_time_hm(value, cfg.store_time_zone))
                        .unwrap_or_else(|| "--:--".to_string());
                    let time_range = format!("  {} - {}", ci_display, co_display);
                    canvas.draw_text_line(&time_range, BitmapAlign::Left, preset.item_style);
                    if has_print_money(staff.staff_payment) {
                        canvas.draw_pair(
                            &format!("  {}:", receipt_label(lang, "Payout")),
                            &money_with_currency_locale(staff.staff_payment, &cur, comma),
                            preset.item_style,
                        );
                    }
                    if let Some(checkout) = &staff.driver_checkout {
                        for row in driver_checkout_rows(checkout) {
                            canvas.draw_pair(
                                &format!("  {}", row.label_with_colon(lang)),
                                &row.format(|amount| {
                                    money_with_currency_locale(amount, &cur, comma)
                                }),
                                if row.strength == RowStrength::Plain {
                                    preset.item_style
                                } else {
                                    preset.section_style
                                },
                            );
                        }
                        continue;
                    }
                    for (label, amount) in z_report_shift_tip_rows(staff) {
                        canvas.draw_pair(
                            &format!("  {}:", receipt_label(lang, label)),
                            &money_with_currency_locale(amount, &cur, comma),
                            preset.item_style,
                        );
                    }
                    if has_print_money(staff.opening_cash) {
                        canvas.draw_pair(
                            &format!("  {}:", receipt_label(lang, "Starting")),
                            &money_with_currency_locale(staff.opening_cash, &cur, comma),
                            preset.item_style,
                        );
                    }
                    canvas.draw_pair(
                        &format!("  {}:", receipt_label(lang, "Orders")),
                        &staff.order_count.to_string(),
                        preset.item_style,
                    );
                    if let Some(collections) = &staff.net_collections {
                        for (index, row) in net_collections_rows(collections).iter().enumerate() {
                            canvas.draw_pair(
                                &format!("  {}:", receipt_label(lang, row.label_key)),
                                &row.format(|amount| {
                                    money_with_currency_locale(amount, &cur, comma)
                                }),
                                if index == 0 {
                                    preset.subtotal_style
                                } else {
                                    preset.item_style
                                },
                            );
                        }
                    } else {
                        for (label_key, amount) in
                            [("Cash", staff.cash_amount), ("Card", staff.card_amount)]
                        {
                            if has_print_money(amount) {
                                canvas.draw_pair(
                                    &format!("  {}:", receipt_label(lang, label_key)),
                                    &money_with_currency_locale(amount, &cur, comma),
                                    preset.item_style,
                                );
                            }
                        }
                        if has_print_money(staff.twint_amount) {
                            canvas.draw_pair(
                                "  TWINT:",
                                &money_with_currency_locale(staff.twint_amount, &cur, comma),
                                preset.item_style,
                            );
                        }
                        canvas.draw_pair(
                            &format!("  {}:", receipt_label(lang, "TOTAL")),
                            &money_with_currency_locale(
                                z_report_staff_payment_total(staff),
                                &cur,
                                comma,
                            ),
                            preset.subtotal_style,
                        );
                    }
                }
            }
            // --- Phone shifts of the unit (founder rule 13/10/2026) ---
            if !doc.phone_shifts.is_empty() {
                canvas.draw_rule();
                canvas.draw_text_line(
                    receipt_label(lang, "PHONE SHIFTS"),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                let phone_money = |amount: f64| money_with_currency_locale(amount, &cur, comma);
                for shift in &doc.phone_shifts {
                    let (title, rows) = z_report_phone_shift_rows(lang, shift, &phone_money);
                    canvas.draw_text_line(&title, BitmapAlign::Left, preset.section_style);
                    canvas.draw_text_line(
                        &format!(
                            "  {}",
                            z_report_phone_shift_time_range(shift, cfg.store_time_zone)
                        ),
                        BitmapAlign::Left,
                        preset.item_style,
                    );
                    for (label, value) in rows {
                        canvas.draw_pair(&format!("  {label}:"), &value, preset.item_style);
                    }
                }
            }

            // --- Expense analysis, including detailed staff payments ---
            if sections.expenses {
                canvas.draw_rule();
                canvas.draw_text_line(
                    receipt_label(lang, "EXPENSES"),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                for expense in &doc.expense_lines {
                    canvas.draw_pair(
                        &format!("{}:", z_report_expense_reason(lang, &expense.reason)),
                        &format!(
                            "-{}",
                            money_with_currency_locale(expense.amount, &cur, comma)
                        ),
                        preset.item_style,
                    );
                }
                if !doc.staff_payment_lines.is_empty() || doc.staff_payments_total != 0.0 {
                    canvas.draw_text_line(
                        receipt_label(lang, "STAFF PAYMENT"),
                        BitmapAlign::Center,
                        preset.section_style,
                    );
                    for payment in &doc.staff_payment_lines {
                        canvas.draw_pair(
                            &format!("{}:", z_report_staff_payment_detail_label(lang, payment)),
                            &format!(
                                "-{}",
                                money_with_currency_locale(payment.amount, &cur, comma)
                            ),
                            preset.item_style,
                        );
                        if !payment.reason.trim().is_empty() {
                            canvas.draw_pair(
                                &format!("  {}:", receipt_label(lang, "Note")),
                                payment.reason.trim(),
                                preset.item_style,
                            );
                        }
                    }
                }
                canvas.draw_rule();
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, "Total Expenses")),
                    &format!(
                        "-{}",
                        money_with_currency_locale(
                            z_report_total_expenses_including_staff(doc),
                            &cur,
                            comma
                        )
                    ),
                    z_report_expense_total_style(&preset),
                );
            }

            if !doc.discarded_corrections.is_empty() {
                canvas.draw_rule();
                canvas.draw_wrapped(
                    receipt_label(lang, "Discarded corrections without money"),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                for row in &doc.discarded_corrections {
                    canvas.draw_wrapped(
                        &z_report_discarded_label(row, lang),
                        BitmapAlign::Left,
                        preset.item_style,
                    );
                    canvas.draw_pair(
                        "",
                        &money_with_currency_locale(
                            row["amountCents"].as_i64().unwrap_or(0) as f64 / 100.0,
                            &cur,
                            comma,
                        ),
                        preset.item_style,
                    );
                }
            }

            // --- Tips by staff, after the staff payments (salon, 21/10/2026) ---
            let staff_tip_rows = z_report_staff_tip_rows(doc);
            if !staff_tip_rows.is_empty() {
                canvas.draw_rule();
                canvas.draw_text_line(
                    receipt_label(lang, "TIPS BY STAFF"),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                for tip in staff_tip_rows {
                    canvas.draw_pair(
                        &format!("{}:", tip.staff_name),
                        &money_with_currency_locale(tip.amount, &cur, comma),
                        preset.item_style,
                    );
                }
            }

            // Platforms (efood/wolt/...): platform-fleet count+amount,
            // own-driver cash/card — mirrors the ΕΞΟΔΑ section shape.
            {
                let (platform_rows, platform_total) = z_report_platform_rows(doc, lang);
                if !platform_rows.is_empty() {
                    canvas.draw_rule();
                    canvas.draw_text_line(
                        receipt_label(lang, "PLATFORMS"),
                        BitmapAlign::Center,
                        preset.section_style,
                    );
                    for row in &platform_rows {
                        canvas.draw_pair(
                            &format!("{}:", row.label),
                            &money_with_currency_locale(row.amount, &cur, comma),
                            preset.item_style,
                        );
                    }
                    canvas.draw_rule();
                    canvas.draw_pair(
                        &format!("{}:", receipt_label(lang, "Platforms Total")),
                        &money_with_currency_locale(platform_total, &cur, comma),
                        z_report_expense_total_style(&preset),
                    );
                }
            }

            // --- Cash drawer reconciliation (penultimate section) ---
            canvas.draw_rule();
            canvas.draw_text_line(
                receipt_label(lang, "CASH DRAWER"),
                BitmapAlign::Left,
                preset.section_style,
            );
            for row in z_report_drawer_equation_rows(doc) {
                let value = format_drawer_equation_amount(row, |amount| {
                    money_with_currency_locale(amount, &cur, comma)
                });
                canvas.draw_pair(
                    &format!("{}:", receipt_label(lang, row.label_key)),
                    &value,
                    preset.item_style,
                );
            }
            draw_gift_close_rows(
                &mut canvas,
                preset,
                z_report_gift_drawer_rows(doc, comma),
                lang,
            );
            canvas.draw_rule();
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Expected In Drawer")),
                &money_with_currency_locale(doc.expected_cash, &cur, comma),
                preset.item_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Counted Cash")),
                &money_with_currency_locale(doc.closing_cash, &cur, comma),
                preset.item_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Variance")),
                &signed_money(doc.cash_variance, |amount| {
                    money_with_currency_locale(amount, &cur, comma)
                }),
                preset.total_style,
            );
            draw_z_report_gift_close_section(
                &mut canvas,
                preset,
                doc,
                lang,
                comma,
                cfg.store_time_zone,
            );

            // Ω4: the records a manager set aside, kept on this till.
            let not_on_server = z_report_not_on_server_rows(doc);
            if !not_on_server.is_empty() {
                canvas.draw_rule();
                canvas.draw_text_line(
                    receipt_label(lang, Z_NOT_ON_SERVER_LABEL),
                    BitmapAlign::Center,
                    preset.section_style,
                );
                for (label_key, amount) in not_on_server {
                    canvas.draw_pair(
                        &format!("{}:", receipt_label(lang, label_key)),
                        &amount
                            .map(|value| money_with_currency_locale(value, &cur, comma))
                            .unwrap_or_default(),
                        preset.item_style,
                    );
                }
            }

            // --- Daily totals ---
            canvas.draw_rule();
            canvas.draw_text_line(
                receipt_label(lang, "TOTAL"),
                BitmapAlign::Center,
                preset.section_style,
            );
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Orders")),
                &doc.total_orders.to_string(),
                preset.item_style,
            );
            for (label, amount) in z_report_payment_display_rows(doc, lang) {
                canvas.draw_pair(
                    &format!("{label}:"),
                    &money_with_currency_locale(amount, &cur, comma),
                    preset.item_style,
                );
            }
            canvas.draw_pair(
                &format!("{}:", receipt_label(lang, "Net")),
                &money_with_currency_locale(doc.net_sales, &cur, comma),
                preset.section_style,
            );
        }
        ReceiptDocument::OrderReceipt(_) | ReceiptDocument::DeliverySlip(_) => {
            return Err("customer documents must use customer raster exact path".to_string())
        }
    }

    // Skip "Thank you" footer for Z-report and shift-checkout receipts
    let skip_footer = matches!(
        document,
        ReceiptDocument::ZReport(_)
            | ReceiptDocument::ShiftCheckout(_)
            | ReceiptDocument::RepairIntake(_)
            | ReceiptDocument::RepairLabel(_)
            | ReceiptDocument::SaleInvoice(_)
    );
    if !skip_footer {
        emit_raster_common_footer(&mut canvas, cfg, lang, preset);
    }

    canvas.report_missing_glyphs("classic raster exact body");

    Ok(canvas.into_cropped())
}

fn render_classic_raster_exact(
    document: &ReceiptDocument,
    cfg: &LayoutConfig,
) -> Result<(Vec<u8>, Vec<RenderWarning>), String> {
    match document {
        ReceiptDocument::OrderReceipt(_) | ReceiptDocument::DeliverySlip(_) => {
            render_classic_customer_raster_exact(document, cfg)
        }
        ReceiptDocument::KitchenTicket(_)
        | ReceiptDocument::RepairIntake(_)
        | ReceiptDocument::RepairLabel(_)
        | ReceiptDocument::SaleInvoice(_)
        | ReceiptDocument::ShiftCheckout(_)
        | ReceiptDocument::ZReport(_) => {
            let image = render_classic_non_customer_raster_exact_ttf(document, cfg)?;
            Ok(finalize_raster_exact_bytes(image, cfg, true))
        }
    }
}

pub fn render_classic_raster_exact_preview_data_url(
    document: &ReceiptDocument,
    cfg: &LayoutConfig,
) -> Result<(String, Vec<RenderWarning>), String> {
    let recorded_layout = document_layout(document, cfg);
    let cfg = recorded_layout.as_ref();
    let body = match document {
        ReceiptDocument::OrderReceipt(_) | ReceiptDocument::DeliverySlip(_) => {
            match render_classic_customer_raster_exact_ttf(document, cfg) {
                Ok(image) => image,
                Err(err) => {
                    tracing::warn!(error = %err, "Raster exact preview TTF render failed; using bitmap fallback");
                    render_classic_customer_raster_exact_bitmap(document, cfg)?
                }
            }
        }
        ReceiptDocument::KitchenTicket(_)
        | ReceiptDocument::RepairIntake(_)
        | ReceiptDocument::RepairLabel(_)
        | ReceiptDocument::SaleInvoice(_)
        | ReceiptDocument::ShiftCheckout(_)
        | ReceiptDocument::ZReport(_) => {
            render_classic_non_customer_raster_exact_ttf(document, cfg)?
        }
    };
    let (composed, warnings) = compose_receipt_like_logo_image(body, cfg);
    let mut encoded = Vec::new();
    image::DynamicImage::ImageLuma8(composed)
        .write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png)
        .map_err(|err| format!("failed to encode preview png: {err}"))?;
    Ok((
        format!("data:image/png;base64,{}", BASE64_STANDARD.encode(encoded)),
        warnings,
    ))
}

fn decode_platform_asset(bytes: &[u8]) -> Option<GrayImage> {
    image::load_from_memory(bytes)
        .ok()
        .map(|img| img.to_luma8())
}

fn platform_logo_image(plugin: &str) -> Option<&'static GrayImage> {
    use std::sync::OnceLock;
    static EFOOD: OnceLock<Option<GrayImage>> = OnceLock::new();
    static WOLT: OnceLock<Option<GrayImage>> = OnceLock::new();
    static BOX: OnceLock<Option<GrayImage>> = OnceLock::new();
    match plugin.trim().to_ascii_lowercase().as_str() {
        "efood" => EFOOD
            .get_or_init(|| decode_platform_asset(EFOOD_LOGO_PNG))
            .as_ref(),
        "wolt" => WOLT
            .get_or_init(|| decode_platform_asset(WOLT_LOGO_PNG))
            .as_ref(),
        "box" => BOX
            .get_or_init(|| decode_platform_asset(BOX_LOGO_PNG))
            .as_ref(),
        _ => None,
    }
}

fn platform_logo_width(plugin: &str, content_width: i32) -> i32 {
    if plugin.trim().eq_ignore_ascii_case("box") {
        // BOX is a square mark, unlike the horizontal efood/Wolt wordmarks.
        ((content_width as f32 * 0.28) as i32).clamp(1, 144)
    } else {
        (content_width as f32 * 0.62) as i32
    }
}

fn platform_icon(bytes: &'static [u8], slot: usize) -> Option<&'static GrayImage> {
    use std::sync::OnceLock;
    static ICONS: [OnceLock<Option<GrayImage>>; 3] =
        [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    ICONS[slot]
        .get_or_init(|| decode_platform_asset(bytes))
        .as_ref()
}

/// The slip's long-form date in the receipt language: «27 Αυγούστου 2026» as
/// efood's own Greek slip writes it, «27 août 2026» in French, and so on
/// (founder, 13/10/2026: every printout follows the app language). The day is
/// the store's: an order at 00:30 in Athens is 21:30 UTC the day before.
fn platform_long_date(lang: &str, created_at: &str, zone: Option<chrono_tz::Tz>) -> Option<String> {
    use chrono::Datelike;
    let (year, month, day) = match crate::store_time::stored_local_date(created_at, zone) {
        Some(date) => (
            date.year().to_string(),
            date.month() as usize,
            date.day() as usize,
        ),
        // A bare calendar date has no instant to convert.
        None => {
            let date_part = created_at.split(['T', ' ']).next()?;
            let mut parts = date_part.split('-');
            let year = parts.next()?.to_string();
            let month: usize = parts.next()?.parse().ok()?;
            let day: usize = parts.next()?.trim_start_matches('0').parse().ok()?;
            (year, month, day)
        }
    };
    if !(1..=12).contains(&month) {
        return None;
    }
    let months: [&str; 12] = match lang {
        "el" => [
            "Ιανουαρίου",
            "Φεβρουαρίου",
            "Μαρτίου",
            "Απριλίου",
            "Μαΐου",
            "Ιουνίου",
            "Ιουλίου",
            "Αυγούστου",
            "Σεπτεμβρίου",
            "Οκτωβρίου",
            "Νοεμβρίου",
            "Δεκεμβρίου",
        ],
        "de" => [
            "Januar",
            "Februar",
            "März",
            "April",
            "Mai",
            "Juni",
            "Juli",
            "August",
            "September",
            "Oktober",
            "November",
            "Dezember",
        ],
        "fr" => [
            "janvier",
            "février",
            "mars",
            "avril",
            "mai",
            "juin",
            "juillet",
            "août",
            "septembre",
            "octobre",
            "novembre",
            "décembre",
        ],
        "it" => [
            "gennaio",
            "febbraio",
            "marzo",
            "aprile",
            "maggio",
            "giugno",
            "luglio",
            "agosto",
            "settembre",
            "ottobre",
            "novembre",
            "dicembre",
        ],
        "sq" => [
            "janar", "shkurt", "mars", "prill", "maj", "qershor", "korrik", "gusht", "shtator",
            "tetor", "nëntor", "dhjetor",
        ],
        _ => [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ],
    };
    let month_name = months[month - 1];
    Some(if lang == "de" {
        format!("{day}. {month_name} {year}")
    } else {
        format!("{day} {month_name} {year}")
    })
}

/// The tiny caption under the payment icon: just «Μετρητά» or «Κάρτα»
/// (founder, 28/08) — the icon itself already says paid (check) vs collect
/// (banknotes). Empty when the ingest gave us nothing.
fn platform_payment_line(info: &PlatformSlipInfo, doc: &OrderReceiptDoc, lang: &str) -> String {
    if info.payment_method.as_deref() == Some("cash") {
        return receipt_label(lang, "Cash").to_string();
    }
    if info.prepaid
        || info.payment_method.as_deref() == Some("online")
        || info.payment_method.as_deref() == Some("card")
    {
        return receipt_label(lang, "Card").to_string();
    }
    // Metadata was incomplete: the persisted payment rows still prove the
    // order is settled, so it never prints as collect-on-handoff.
    if !doc.payments.is_empty() {
        return receipt_label(lang, "Paid").to_string();
    }
    String::new()
}

// The slip prints NO carrier line at all — the founder removed «Δικός σας
// διανομέας» on 28/08 and «Διανομέας πλατφόρμας» on 29/08 after the first
// real production order: the store always knows who carries its orders, the
// label was pure noise on the paper.

/// The destination/contact block a driver fulfills with — present whenever
/// the order carries delivery data, regardless of who carries it.
/// Split a combined «Λεωφόρος Ηρακλείου 409, 14122, Αθήνα» delivery address
/// into (street, postal, city). A comma-separated part whose digits form a
/// 5-digit number is the postal code; the alphabetic part after it is the
/// city. Conservative on purpose: with no postal token the string stays
/// whole, so district names never get eaten by mistake.
fn split_combined_address(address: &str) -> (String, Option<String>, Option<String>) {
    let mut street_parts: Vec<&str> = Vec::new();
    let mut postal: Option<String> = None;
    let mut city: Option<String> = None;
    for raw in address.split(',') {
        let part = raw.trim();
        if part.is_empty() {
            continue;
        }
        let compact: String = part.chars().filter(|c| !c.is_whitespace()).collect();
        let is_postal = compact.len() == 5 && compact.chars().all(|c| c.is_ascii_digit());
        if is_postal && postal.is_none() && !street_parts.is_empty() {
            postal = Some(compact);
        } else if postal.is_some() && city.is_none() && part.chars().any(char::is_alphabetic) {
            city = Some(part.to_string());
        } else {
            street_parts.push(part);
        }
    }
    (street_parts.join(", "), postal, city)
}

fn uses_wolt_contact_fields(doc: &OrderReceiptDoc) -> bool {
    doc.platform_slip
        .as_ref()
        .map_or(doc.compact_wolt_contact, |info| {
            info.plugin.eq_ignore_ascii_case("wolt")
        })
}

fn platform_delivery_lines(doc: &OrderReceiptDoc, lang: &str) -> Vec<(String, String)> {
    // Wolt may withhold the destination. Other providers keep the fixed
    // contact form (28/08): on their delivery slips all seven
    // labels ALWAYS print, in this order, like efood's own template — a
    // missing field stays visibly blank for handwriting instead of silently
    // vanishing. Non-delivery platform orders keep only the filled lines.
    // The address row is street-only («όχι μονοκόμματη»): postal and city
    // ride in their own rows, extracted from the combined string when the
    // dedicated fields are empty.
    let force_full =
        doc.order_type.trim().eq_ignore_ascii_case("delivery") && !uses_wolt_contact_fields(doc);
    let raw_address = doc.delivery_address.as_deref().map(str::trim).unwrap_or("");
    let (street, extracted_postal, extracted_city) = split_combined_address(raw_address);
    let field = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToString::to_string)
    };
    let city = field(doc.delivery_city.as_deref()).or(extracted_city);
    let postal = field(doc.delivery_postal_code.as_deref()).or(extracted_postal);

    let mut lines = Vec::new();
    let mut push = |label: &str, value: String| {
        if force_full || !value.is_empty() {
            lines.push((receipt_label(lang, label).to_string(), value));
        }
    };
    push(
        "Customer",
        field(doc.customer_name.as_deref()).unwrap_or_default(),
    );
    push("Address", street);
    push("City", city.unwrap_or_default());
    push("Postal Code", postal.unwrap_or_default());
    push(
        "Floor",
        field(doc.delivery_floor.as_deref()).unwrap_or_default(),
    );
    push(
        "Name on ringer",
        field(doc.name_on_ringer.as_deref()).unwrap_or_default(),
    );
    push(
        "Phone",
        field(doc.customer_phone.as_deref()).unwrap_or_default(),
    );
    if let Some(driver) = field(doc.driver_name.as_deref()) {
        lines.push((receipt_label(lang, "Driver").to_string(), driver));
    }
    lines
}

/// Consecutive items of the same offer carry the same «Offer name — comment»
/// note prefix; print the offer name once and only the item's own comment on
/// the repeats, mirroring how a human reads the deal block.
fn platform_item_note_display(note: &str, last_prefix: &mut Option<String>) -> Option<String> {
    let (prefix, rest) = match note.split_once(" — ") {
        Some((prefix, rest)) => (prefix.trim(), Some(rest.trim())),
        None => (note.trim(), None),
    };
    let repeated = last_prefix.as_deref() == Some(prefix);
    *last_prefix = Some(prefix.to_string());
    if repeated {
        rest.filter(|value| !value.is_empty())
            .map(ToString::to_string)
    } else {
        Some(note.trim().to_string())
    }
}

fn platform_slip_item_note(
    info: &PlatformSlipInfo,
    item: &ReceiptItem,
    last_prefix: &mut Option<String>,
) -> Option<String> {
    let note = item.note.as_deref()?;
    if note.trim().is_empty() {
        return None;
    }
    if info.plugin.eq_ignore_ascii_case("box") {
        return Some(note.to_owned());
    }
    platform_item_note_display(note.trim(), last_prefix).map(|note| platform_uppercase(&note))
}

fn platform_short_code(info: &PlatformSlipInfo, doc: &OrderReceiptDoc) -> String {
    info.short_code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| extract_short_order_number(&doc.order_number).to_string())
}

/// Faithful platform slip, TTF raster path — pixel-modeled on the founder's
/// real efood slips (#4579 & #4585, 27/08/2026): platform logo, icon header
/// row (type · pickup time + carrier · payment), big LEFT-aligned short code,
/// items with «**» comments and material lines, heavy totals rules, the long
/// order code right-aligned at the foot, store identity in a two-column footer.
/// Title-case order-type for the slip's tiny icon caption («Παράδοση»),
/// where the shared translate_order_type is deliberately all-caps.
fn platform_order_type_caption(lang: &str, order_type: &str) -> String {
    let normalized = order_type.trim().to_ascii_lowercase().replace('-', "_");
    if lang == "el" {
        match normalized.as_str() {
            "pickup" => return "Παραλαβή".to_string(),
            "service" => return "Υπηρεσίες".to_string(),
            "delivery" => return "Παράδοση".to_string(),
            "dine_in" => return "Επιτόπου".to_string(),
            "takeaway" => return "Take away".to_string(),
            _ => {}
        }
    }
    // Other languages: soften the shared all-caps into Title case.
    let upper = translate_order_type(lang, order_type);
    let mut chars = upper.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => upper,
    }
}

/// Greek uppercase drops the tonos — «Φράουλες» prints «ΦΡΑΟΥΛΕΣ», exactly
/// as efood's own slips set it. Rust's to_uppercase keeps the accent (ά→Ά),
/// which reads as a smudge on thermal paper. Diaeresis (Ϊ/Ϋ) is kept.
pub(crate) fn platform_uppercase(text: &str) -> String {
    text.to_uppercase()
        .chars()
        .map(|ch| match ch {
            'Ά' => 'Α',
            'Έ' => 'Ε',
            'Ή' => 'Η',
            'Ί' => 'Ι',
            'Ό' => 'Ο',
            'Ύ' => 'Υ',
            'Ώ' => 'Ω',
            _ => ch,
        })
        .collect()
}

fn is_platform_order_code_note(doc: &OrderReceiptDoc, note: &str, lang: &str) -> bool {
    note.starts_with("ΚΩΔΙΚΟΣ ΠΑΡΑΓΓΕΛΙΑΣ")
        || note.starts_with(&format!("{}:", receipt_label(lang, "Order Code")))
        || doc
            .platform_slip
            .as_ref()
            .and_then(|info| info.external_order_id.as_deref())
            .is_some_and(|code| {
                note.split_once(':').is_some_and(|(label, value)| {
                    value.trim() == code
                        && ["el", "en", "de", "fr", "it", "sq"]
                            .iter()
                            .any(|lang| label.trim() == receipt_label(lang, "Order Code"))
                })
            })
}

fn platform_order_level_notes<'a>(doc: &'a OrderReceiptDoc, lang: &str) -> Vec<&'a str> {
    let Some(info) = &doc.platform_slip else {
        return doc
            .order_notes
            .iter()
            .take(doc.platform_comment_note_count.unwrap_or_default())
            .map(String::as_str)
            .filter(|note| !note.trim().is_empty())
            .collect();
    };
    doc.order_notes
        .iter()
        .take(
            info.platform_customer_note_count
                .unwrap_or(doc.order_notes.len()),
        )
        .map(|note| {
            if info.is_box() {
                note.as_str()
            } else {
                note.trim()
            }
        })
        .filter(|note| {
            !note.trim().is_empty()
                && (info.platform_customer_note_count.is_some()
                    || info.is_box()
                    || !is_platform_order_code_note(doc, note, lang))
        })
        .collect()
}

/// Keep the customer's spacing when wrapping a physical line.
fn wrap_platform_comment_line<'a>(
    mut line: &'a str,
    width: usize,
    measure: impl Fn(&str) -> usize,
) -> Vec<&'a str> {
    let mut wrapped = Vec::new();
    while measure(line) > width {
        let mut end = 0;
        let mut word_break = 0;
        for (index, ch) in line.char_indices() {
            let next = index + ch.len_utf8();
            if end != 0 && measure(&line[..next]) > width {
                break;
            }
            end = next;
            if ch.is_whitespace() {
                word_break = end;
            }
        }
        let split = if word_break > 0 { word_break } else { end };
        wrapped.push(&line[..split]);
        line = &line[split..];
    }
    wrapped.push(line);
    wrapped
}

fn draw_platform_comment_ttf(
    canvas: &mut TtfReceiptComposer,
    comment: &str,
    lang: &str,
    style: RasterTextStyle,
) {
    let lines = capped_platform_comment_lines(
        comment,
        canvas.content_width as usize,
        |text| canvas.text_width(text, style) as usize,
        "…",
    );
    canvas.draw_wrapped(receipt_label(lang, "Comments:"), BitmapAlign::Left, style);
    for line in lines {
        canvas.draw_text_line(&line, BitmapAlign::Left, style);
    }
}

fn draw_platform_slip_ttf(
    canvas: &mut TtfReceiptComposer,
    doc: &OrderReceiptDoc,
    info: &PlatformSlipInfo,
    cfg: &LayoutConfig,
    lang: &str,
    cur: &str,
    comma: bool,
) {
    let preset = canvas.preset;
    let body = preset.item_style;
    let small = preset.contact_style;
    let bold_of = |style: RasterTextStyle| RasterTextStyle {
        weight: RasterTextWeight::Bold,
        ..style
    };
    let scaled = |style: RasterTextStyle, factor: f32| RasterTextStyle {
        size_px: style.size_px * factor,
        line_height: ((style.line_height as f32) * factor).round() as i32,
        ..style
    };

    // ── Logo (the real mark; wordmark text only as fallback) ──
    if let Some(logo) = platform_logo_image(&info.plugin) {
        let target_w = platform_logo_width(&info.plugin, canvas.content_width);
        canvas.draw_image_centered(logo, target_w, preset.medium_gap);
    } else {
        canvas.draw_text_line(
            &info.plugin.to_uppercase(),
            BitmapAlign::Center,
            bold_of(scaled(body, 2.0)),
        );
    }
    if info.is_test {
        canvas.draw_text_line(
            receipt_label(lang, "TEST ORDER"),
            BitmapAlign::Center,
            bold_of(body),
        );
    }
    if matches!(
        doc.status.as_str(),
        "completed" | "delivered" | "cancelled" | "canceled" | "refunded"
    ) {
        if let Some(label) = doc.status_label.as_deref().filter(|v| !v.is_empty()) {
            canvas.draw_text_line(
                &status_label_text(lang, label),
                BitmapAlign::Center,
                bold_of(body),
            );
        }
        if let Some(reason) = doc.cancellation_reason.as_deref().filter(|v| !v.is_empty()) {
            canvas.draw_wrapped(reason, BitmapAlign::Center, small);
        }
    }

    // ── Icon header row: [home/caption] [BIG time + rider] [icon/caption] ──
    // Each corner is one block: tiny caption under its icon, icon centered
    // over the caption's width (founder, 28/08).
    let row_top = canvas.y;
    let icon_w = (canvas.content_width as f32 * 0.14).clamp(40.0, 96.0) as i32;
    let caption_style = scaled(small, 0.7);
    // Plain case («Παράδοση»), not uppercase (founder, 28/08).
    let left_caption = platform_order_type_caption(lang, &doc.order_type);
    let right_caption = platform_payment_line(info, doc, lang);
    let left_caption_w = canvas.text_width(&left_caption, caption_style);
    let right_caption_w = if right_caption.is_empty() {
        0
    } else {
        canvas.text_width(&right_caption, caption_style)
    };
    // Pull the corner blocks inward from the paper edges (founder, 28/08).
    let edge_inset = (canvas.content_width as f32 * 0.05) as i32;
    let left_block_w = icon_w.max(left_caption_w);
    let right_block_w = icon_w.max(right_caption_w);
    let left_block_x = canvas.left_margin + edge_inset;
    let right_block_x = canvas.left_margin + canvas.content_width - right_block_w - edge_inset;

    let mut left_h = 0;
    if let Some(icon) = platform_icon(PLATFORM_ICON_HOME_PNG, 0) {
        let icon_x = left_block_x + (left_block_w - icon_w) / 2;
        let (_, h) = canvas.blit_image_at(icon, icon_x, row_top, icon_w);
        left_h = h;
    }
    let mut right_h = 0;
    // The real slips pair the payment state with an icon: check = paid by
    // card/online (#4587), banknotes = cash to collect (#4586).
    let paid = info.prepaid
        || info.payment_method.as_deref() == Some("online")
        || !doc.payments.is_empty();
    let payment_icon = if paid {
        platform_icon(PLATFORM_ICON_CHECK_PNG, 1)
    } else {
        platform_icon(PLATFORM_ICON_MONEY_PNG, 2)
    };
    if let Some(icon) = payment_icon {
        let icon_x = right_block_x + (right_block_w - icon_w) / 2;
        let (_, h) = canvas.blit_image_at(icon, icon_x, row_top, icon_w);
        right_h = h;
    }
    // Center block: just the BIG promised time (and the platform rider line
    // when one exists) — constrained between the corner blocks.
    let center_pad = 10;
    let center_x = left_block_x + left_block_w + center_pad;
    let center_w = (right_block_x - center_pad - center_x).max(60);
    let time_source = info.ready_at.as_deref().unwrap_or(&doc.created_at);
    let time = format_datetime_human(time_source, cfg.store_time_zone)
        .split(' ')
        .nth(1)
        .map(|t| t.chars().take(5).collect::<String>())
        .unwrap_or_default();
    let mut center_y = row_top;
    let time_style = bold_of(scaled(body, 1.5));
    center_y = canvas.draw_centered_wrapped_in(&time, center_x, center_w, time_style, center_y);

    // Tiny captions centered under their icons, below BOTH the icons and the
    // center block — the vertical separation is what makes overlap
    // impossible on narrow paper.
    let labels_y = (row_top + left_h.max(right_h) + 2).max(center_y + 2);
    canvas.draw_text_at_position(
        &left_caption,
        left_block_x + (left_block_w - left_caption_w) / 2,
        caption_style,
        labels_y,
    );
    if !right_caption.is_empty() {
        canvas.draw_text_at_position(
            &right_caption,
            right_block_x + (right_block_w - right_caption_w) / 2,
            caption_style,
            labels_y,
        );
    }
    let row_bottom = labels_y + caption_style.line_height;
    canvas.y = row_bottom + preset.medium_gap;

    canvas.draw_thick_rule();

    // ── The rider-facing code: big, LEFT-aligned, plain black-on-white ──
    canvas.draw_text_line(
        &format!("#{}", platform_short_code(info, doc)),
        BitmapAlign::Left,
        bold_of(scaled(body, 2.4)),
    );
    canvas.draw_rule();
    // The customer's order-level note gets its own block above the items,
    // exactly where efood prints it (slip #4583).
    let comment = platform_comment(doc, lang);
    let other_notes = platform_remaining_order_notes(doc, lang)
        .into_iter()
        .map(str::trim)
        .filter(|note| {
            !note.is_empty()
                && (is_box_platform_slip(doc) || !is_platform_order_code_note(doc, note, lang))
        })
        .collect::<Vec<_>>();
    let comment_start = canvas.y;
    if let Some(comment) = &comment {
        draw_platform_comment_ttf(canvas, comment, lang, bold_of(body));
    }
    let comment_height = canvas.y - comment_start;
    for note in &other_notes {
        canvas.draw_wrapped(
            &platform_uppercase(note.trim()),
            BitmapAlign::Left,
            bold_of(body),
        );
    }
    if comment.is_some() || !other_notes.is_empty() {
        let rule_start = canvas.y;
        canvas.draw_rule();
        if comment.is_some() {
            let extra_rule = if other_notes.is_empty() {
                canvas.y - rule_start
            } else {
                0
            };
            reserve_raster_comment_height(&mut canvas.image, comment_height + extra_rule);
        }
    }

    // Destination block (store-driven platform orders still need it).
    let delivery_lines = platform_delivery_lines(doc, lang);
    if !delivery_lines.is_empty() {
        for (label, value) in &delivery_lines {
            canvas.draw_pair(&format!("{label}:"), value, small);
        }
        canvas.draw_rule();
    }

    // ── Items: bold name; ** comment; materials; then the price on its own
    // right-aligned line BELOW the materials (founder, 28/08) ──
    let mut last_note_prefix: Option<String> = None;
    for item in &doc.items {
        canvas.draw_wrapped(
            &format!("{} {}", qty(item.quantity), item.name.trim()),
            BitmapAlign::Left,
            bold_of(body),
        );
        if let Some(note) = platform_slip_item_note(info, item, &mut last_note_prefix) {
            // «***» and regular weight — the real slip keeps item comments
            // lighter than the bold names so they never read as materials.
            canvas.draw_wrapped(&format!("*** {note}"), BitmapAlign::Left, small);
        }
        // Materials: smaller and lighter than the item name, pushed clearly
        // to the right so they read as ingredients, and wrapped inside the
        // indented column so long names never collide (founder, 28/08).
        let materials_style = scaled(small, 0.85);
        let materials_x = canvas.left_margin + 48;
        let materials_w = (canvas.content_width - 48).max(60);
        // Materials keep the platform's own casing («Ψωμί sandwich XL
        // ψημένο») — uppercasing made them read heavier than they are
        // (founder, 28/08).
        let (with_items, without_items) = split_customizations(item);
        for line in with_items {
            let text = customization_display(lang, line, false);
            canvas.y =
                canvas.draw_wrapped_at(&text, materials_x, materials_w, materials_style, canvas.y);
        }
        for line in without_items {
            let text = format!(
                "{} {}",
                receipt_label(lang, "Without"),
                customization_display(lang, line, false)
            );
            canvas.y =
                canvas.draw_wrapped_at(&text, materials_x, materials_w, materials_style, canvas.y);
        }
        canvas.draw_text_line(
            &receipt_item_amount(item, money_with_currency_locale(item.total, cur, comma)),
            BitmapAlign::Right,
            bold_of(body),
        );
    }

    // ── Totals with the slip's heavy rules ──
    canvas.draw_thick_rule();
    for legend in &doc.vat_legend {
        canvas.draw_wrapped(legend, BitmapAlign::Left, preset.customization_style);
    }
    for total in &doc.totals {
        let style = if total.emphasize {
            bold_of(scaled(body, 1.2))
        } else {
            body
        };
        if total.emphasize {
            canvas.draw_thick_rule();
        }
        canvas.draw_pair(
            receipt_label(lang, &total.label),
            &money_with_currency_locale(total.amount, cur, comma),
            style,
        );
    }

    // ── Right-aligned date + long order code ──
    canvas.add_gap(preset.medium_gap);
    if let Some(date) = platform_long_date(lang, &doc.created_at, cfg.store_time_zone) {
        canvas.draw_text_line(&date, BitmapAlign::Right, body);
    }
    if let Some(code) = info
        .external_order_id
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        canvas.draw_text_line(
            &format!("{}:", receipt_label(lang, "Order Code")),
            BitmapAlign::Right,
            small,
        );
        canvas.draw_text_line(code, BitmapAlign::Right, bold_of(body));
    }
    canvas.draw_thick_rule();

    // ── Footer: store identity full-width, then the thanks alone at the
    // very bottom (founder, 28/08) ──
    let mut footer_y = canvas.draw_wrapped_at(
        &cfg.organization_name,
        canvas.left_margin,
        canvas.content_width,
        bold_of(small),
        canvas.y,
    );
    if let Some(address) = cfg
        .store_address
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        footer_y = canvas.draw_wrapped_at(
            address,
            canvas.left_margin,
            canvas.content_width,
            small,
            footer_y,
        );
    }
    if let Some(phone) = cfg
        .store_phone
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        footer_y = canvas.draw_wrapped_at(
            phone,
            canvas.left_margin,
            canvas.content_width,
            small,
            footer_y,
        );
    }
    canvas.y = footer_y + preset.small_gap;
    canvas.draw_wrapped(
        receipt_label(lang, "NOT A FISCAL RECEIPT"),
        BitmapAlign::Center,
        preset.footer_star_style,
    );
    let thanks = receipt_label(lang, "Thank you for your order");
    canvas.draw_wrapped(thanks, BitmapAlign::Center, small);
    canvas.y += preset.medium_gap;
}

/// Faithful platform slip, ESC/POS text path (store header already emitted by
/// the shared emit_header above the document body).
fn emit_platform_order_notes(
    builder: &mut EscPosBuilder,
    doc: &OrderReceiptDoc,
    lang: &str,
    width: usize,
) {
    let comment = platform_comment(doc, lang);
    let other_notes = if is_box_platform_slip(doc) {
        platform_remaining_order_notes(doc, lang)
            .into_iter()
            .map(str::trim)
            .filter(|note| !note.is_empty())
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if let Some(comment) = &comment {
        builder.with_platform_text(|builder| {
            builder.with_bold(|builder| {
                emit_wrapped(builder, receipt_label(lang, "Comments:"), width);
                // The text printer code pages have no one-cell ellipsis.
                for line in capped_platform_comment_lines(
                    comment,
                    width,
                    |text| text.chars().count(),
                    "...",
                ) {
                    builder.text(&line).lf();
                }
            });
        });
    }
    for note in &other_notes {
        for line in note.lines() {
            emit_wrapped(builder, line, width);
        }
    }
    if comment.is_some() || !other_notes.is_empty() {
        emit_rule(builder, width, '-');
    }
}

fn emit_platform_slip_escpos(
    builder: &mut EscPosBuilder,
    doc: &OrderReceiptDoc,
    info: &PlatformSlipInfo,
    lang: &str,
    cur: &str,
    width: usize,
    comma: bool,
    use_star_commands: bool,
    zone: Option<chrono_tz::Tz>,
    cfg: &LayoutConfig,
) {
    fn set_reverse(builder: &mut EscPosBuilder, use_star: bool, on: bool) {
        if use_star {
            builder.star_reverse(on);
        } else {
            builder.reverse(on);
        }
    }
    fn emit_banner(builder: &mut EscPosBuilder, use_star: bool, width: usize, text: &str) {
        let text_len = text.chars().count();
        let pad_total = width.saturating_sub(text_len);
        let pad_left = pad_total / 2;
        let padded = format!(
            "{}{}{}",
            " ".repeat(pad_left),
            text,
            " ".repeat(pad_total - pad_left)
        );
        builder.center().bold(true);
        set_reverse(builder, use_star, true);
        builder.text(&padded).lf();
        set_reverse(builder, use_star, false);
        builder.bold(false);
        builder.left();
    }

    if let Some(logo) =
        platform_logo_image(&info.plugin).filter(|_| info.plugin.trim().eq_ignore_ascii_case("box"))
    {
        let paper_width = default_printable_width_dots_for_paper(cfg.paper_width) as u32;
        let content_width = u32::from(cfg.printable_width_dots).clamp(1, paper_width);
        let logo_width = platform_logo_width(&info.plugin, content_width as i32) as u32;
        let logo_height = (logo.height() * logo_width / logo.width()).max(1);
        let resized = image::imageops::resize(
            logo,
            logo_width,
            logo_height,
            image::imageops::FilterType::Triangle,
        );
        let mut centered = GrayImage::from_pixel(paper_width, logo_height, Luma([255]));
        copy_gray_image(&mut centered, &resized, (paper_width - logo_width) / 2, 0);
        let (width_bytes, height_dots, data) =
            grayscale_to_raster_bytes(&centered, cfg.raster_threshold.clamp(40, 240));
        if use_star_commands {
            builder.star_raster_image(width_bytes, height_dots, &data);
            // Star's raster helper resets the printer. Restore the text
            // configuration before printing Greek items and the order code.
            let _ = apply_character_set(
                builder,
                &cfg.character_set,
                cfg.greek_render_mode.as_deref(),
                cfg.escpos_code_page,
                true,
            );
            match cfg.font_type {
                FontType::A => {
                    builder.font_a();
                }
                FontType::B => {
                    builder.font_b();
                }
            }
            if cfg.template == ReceiptTemplate::Classic {
                builder.text_size(2, 2);
            }
        } else {
            builder.raster_image(width_bytes, height_dots, &data);
        }
        builder.lf().left();
    } else {
        emit_banner(
            builder,
            use_star_commands,
            width,
            &info.plugin.to_uppercase(),
        );
    }
    if info.is_test {
        builder.center().bold(true);
        builder.text(receipt_label(lang, "TEST ORDER")).lf();
        builder.bold(false);
        builder.left();
    }
    if matches!(
        doc.status.as_str(),
        "completed" | "delivered" | "cancelled" | "canceled" | "refunded"
    ) {
        builder.center().bold(true);
        if let Some(label) = doc.status_label.as_deref().filter(|v| !v.is_empty()) {
            builder.text(&status_label_text(lang, label)).lf();
        }
        builder.bold(false);
        if let Some(reason) = doc.cancellation_reason.as_deref().filter(|v| !v.is_empty()) {
            emit_wrapped(builder, reason, width);
        }
        builder.left();
    }
    emit_rule(builder, width, '-');
    let order_type_display = translate_order_type(lang, &doc.order_type);
    builder.center();
    builder
        .text(&format!(
            "{} {}",
            order_type_display,
            format_datetime_human(&doc.created_at, zone)
        ))
        .lf();
    let payment = platform_payment_line(info, doc, lang);
    if !payment.is_empty() {
        builder.text(&payment).lf();
    }
    builder.left();
    emit_rule(builder, width, '-');
    emit_banner(
        builder,
        use_star_commands,
        width,
        &format!("#{}", platform_short_code(info, doc)),
    );
    emit_rule(builder, width, '-');
    emit_platform_order_notes(builder, doc, lang, width);
    let delivery_lines = platform_delivery_lines(doc, lang);
    if !delivery_lines.is_empty() {
        for (label, value) in &delivery_lines {
            emit_pair(builder, &format!("{label}:"), value, width);
        }
        emit_rule(builder, width, '-');
    }
    let mut last_note_prefix: Option<String> = None;
    for item in &doc.items {
        // Name first, materials beneath, then the price right-aligned on its
        // own line BELOW the materials (founder, 28/08).
        emit_wrapped(
            builder,
            &format!("{} {}", qty(item.quantity), item.name.trim()),
            width,
        );
        if let Some(note) = platform_slip_item_note(info, item, &mut last_note_prefix) {
            builder.bold(true);
            emit_wrapped(builder, &format!("** {note}"), width);
            builder.bold(false);
        }
        let (with_items, without_items) = split_customizations(item);
        for line in with_items {
            builder
                .text(&format!(
                    "    {}",
                    platform_uppercase(&customization_display(lang, line, false))
                ))
                .lf();
        }
        for line in without_items {
            builder
                .text(&format!(
                    "    {} {}",
                    platform_uppercase(receipt_label(lang, "Without")),
                    platform_uppercase(&customization_display(lang, line, false))
                ))
                .lf();
        }
        let price = receipt_item_amount(item, money_with_currency_locale(item.total, cur, comma));
        let pad = width.saturating_sub(price.chars().count());
        builder.text(&format!("{}{}", " ".repeat(pad), price)).lf();
    }
    emit_rule(builder, width, '-');
    for legend in &doc.vat_legend {
        emit_wrapped(builder, legend, width);
    }
    for total in &doc.totals {
        if total.emphasize {
            builder.bold(true);
        }
        let label = receipt_label(lang, &total.label);
        let amount = money_with_currency_locale(total.amount, cur, comma);
        if total.label == "Driver tip" {
            builder.with_platform_text(|builder| emit_pair(builder, label, &amount, width));
        } else {
            emit_pair(builder, label, &amount, width);
        }
        if total.emphasize {
            builder.bold(false);
        }
    }
    emit_rule(builder, width, '-');
    builder.center();
    builder
        .text(&format_datetime_human(&doc.created_at, zone))
        .lf();
    if let Some(code) = info
        .external_order_id
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        builder.bold(true);
        builder
            .text(&format!("{}: {}", receipt_label(lang, "Order Code"), code))
            .lf();
        builder.bold(false);
    }
    emit_centered_wrapped(builder, receipt_label(lang, "NOT A FISCAL RECEIPT"), width);
    builder
        .text(receipt_label(lang, "Thank you for your order"))
        .lf();
    builder.left();
}

pub fn render_escpos(document: &ReceiptDocument, cfg: &LayoutConfig) -> EscPosRender {
    let recorded_layout = document_layout(document, cfg);
    let cfg = recorded_layout.as_ref();
    let doc_target = escpos_document_target(document);
    let style = escpos_style(cfg, doc_target);
    let classic_customer_layout = !style.modern && doc_target.is_customer_receipt();
    let mut warnings = Vec::new();
    let payment_warning_doc = match document {
        ReceiptDocument::OrderReceipt(doc) | ReceiptDocument::DeliverySlip(doc) => Some(doc),
        _ => None,
    };
    if payment_warning_doc.is_some_and(has_payment_amount_warning) {
        warnings.push(RenderWarning {
            code: "payment_amount_unavailable".to_string(),
            message:
                "Payment amount unavailable from stored payment rows; rendered method only from order snapshot"
                    .to_string(),
        });
    }
    if !style.modern && cfg.classic_customer_render_mode == ClassicCustomerRenderMode::RasterExact {
        match render_classic_raster_exact(document, cfg) {
            Ok((bytes, raster_warnings)) => {
                warnings.extend(raster_warnings);
                return EscPosRender {
                    bytes,
                    warnings,
                    body_mode: EscPosBodyMode::RasterExact,
                };
            }
            Err(err) => warnings.push(RenderWarning {
                code: "raster_exact_fallback".to_string(),
                message: format!("Raster exact render failed; falling back to text mode ({err})"),
            }),
        }
    }
    // Frozen document currency is applied above. Raster uses embedded fonts;
    // text output of any template depends on the printer's code-page support.
    let mut text_layout = cfg.clone();
    let euro_supported = normalize_currency_symbol_for_layout(
        " €",
        &cfg.character_set,
        cfg.escpos_code_page,
        cfg.detected_brand,
    )
    .contains('€');
    if !euro_supported {
        text_layout.currency_symbol = text_layout.currency_symbol.replace('€', "EUR");
    }
    let cfg = &text_layout;
    let use_star_commands = is_star_line_mode(cfg);
    let mut builder = if use_star_commands {
        EscPosBuilder::new()
            .with_paper(cfg.paper_width)
            .with_star_line_mode()
    } else {
        EscPosBuilder::new().with_paper(cfg.paper_width)
    };
    // Banners and gift-close rows carry their own currency text too.
    builder = builder.with_euro_fallback(!euro_supported);
    builder.init();
    warnings.extend(apply_character_set(
        &mut builder,
        &cfg.character_set,
        cfg.greek_render_mode.as_deref(),
        cfg.escpos_code_page,
        use_star_commands,
    ));
    let render_font = cfg.font_type;
    match render_font {
        FontType::A => {
            builder.font_a();
        }
        FontType::B => {
            builder.font_b();
        }
    }
    // Classic layout: double text size (2×2) for larger thermal print output.
    // Halve effective width since each character now occupies 2 columns.
    let width = if !style.modern {
        builder.text_size(2, 2);
        cfg.paper_width.chars() / 2
    } else {
        cfg.paper_width.chars()
    };
    if !matches!(
        document,
        ReceiptDocument::RepairIntake(_)
            | ReceiptDocument::RepairLabel(_)
            | ReceiptDocument::SaleInvoice(_)
    ) {
        emit_header(&mut builder, cfg, style, doc_target, &mut warnings);
    }

    let lang = cfg.language.as_str();
    let comma = cfg.decimal_comma;
    if let ReceiptDocument::OrderReceipt(doc) | ReceiptDocument::DeliverySlip(doc) = document {
        if let Some(info) = doc.platform_slip.as_ref() {
            emit_platform_slip_escpos(
                &mut builder,
                doc,
                info,
                lang,
                &cfg.currency_symbol,
                width,
                comma,
                use_star_commands,
                cfg.store_time_zone,
                cfg,
            );
            if use_star_commands {
                builder.lf().lf().lf().lf().star_cut();
            } else {
                builder.feed(4).cut();
            }
            return EscPosRender {
                bytes: builder.build(),
                warnings,
                body_mode: EscPosBodyMode::Text,
            };
        }
    }
    match document {
        ReceiptDocument::OrderReceipt(doc) => {
            let render_delivery_block = should_render_delivery_block(doc);
            let order_type_display = translate_order_type(lang, &doc.order_type);
            let cur = cfg.currency_symbol.as_str();
            {
                let order_label = receipt_label(lang, "Order");
                let type_label = receipt_label(lang, "Type");
                if style.modern {
                    // Modern: bordered order-type box + meta-grid pairs (matches HTML preview)
                    emit_rule(&mut builder, width, '-');
                    builder.center().bold(true);
                    builder.text(&format!("[ {} ]", order_type_display)).lf();
                    builder.bold(false).left();
                    if let Some(status_label) =
                        doc.status_label.as_deref().filter(|s| !s.is_empty())
                    {
                        builder.center().bold(true);
                        builder.text(&status_label_text(lang, status_label)).lf();
                        builder.bold(false).left();
                    }
                    emit_pair(
                        &mut builder,
                        receipt_label(lang, "Order"),
                        &format!("#{}", doc.order_number),
                        width,
                    );
                    emit_pair(
                        &mut builder,
                        receipt_label(lang, "Date"),
                        &format_datetime_human(&doc.created_at, cfg.store_time_zone),
                        width,
                    );
                    if let Some(table) = doc
                        .table_number
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        emit_pair(&mut builder, receipt_label(lang, "Table"), table, width);
                    }
                    if let Some(customer) = doc
                        .customer_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, "Customer"),
                            customer,
                            width,
                        );
                    }
                    if !render_delivery_block {
                        if let Some(phone) = doc
                            .customer_phone
                            .as_deref()
                            .map(str::trim)
                            .filter(|v| !v.is_empty())
                        {
                            emit_pair(&mut builder, receipt_label(lang, "Phone"), phone, width);
                        }
                    }
                } else {
                    // Classic: reverse (white-on-black) banner for order number
                    // Uppercase label (Παραγγελία → ΠΑΡΑΓΓΕΛΙΑ) and use short
                    // order number (ORD-20260303-00019 → 00019).
                    let order_label_upper = order_label.to_uppercase();
                    let short_number = extract_short_order_number(&doc.order_number);
                    let banner_text = format!("{} #{}", order_label_upper, short_number);
                    let text_len = banner_text.chars().count();
                    // Pad to full paper width for a solid black bar
                    let pad_total = width.saturating_sub(text_len);
                    let pad_left = pad_total / 2;
                    let pad_right = pad_total - pad_left;
                    let padded = format!(
                        "{}{}{}",
                        " ".repeat(pad_left),
                        banner_text,
                        " ".repeat(pad_right),
                    );
                    if !classic_customer_layout {
                        emit_rule(&mut builder, width, style.profile.block_rule);
                    }
                    builder.center().bold(true);
                    if use_star_commands {
                        builder.star_reverse(true);
                    } else {
                        builder.reverse(true);
                    }
                    builder.text(&padded).lf();
                    if use_star_commands {
                        builder.star_reverse(false);
                    } else {
                        builder.reverse(false);
                    }
                    builder.bold(false);
                    builder.left();
                    if let Some(status_label) =
                        doc.status_label.as_deref().filter(|s| !s.is_empty())
                    {
                        builder.center().bold(true);
                        builder.text(&status_label_text(lang, status_label)).lf();
                        builder.bold(false).left();
                    }
                    // Date with full year + single-space pipes
                    let meta_line = format!(
                        "{} | {}: {}",
                        format_datetime_human(&doc.created_at, cfg.store_time_zone)
                            .replace(' ', " | "),
                        type_label,
                        order_type_display,
                    );
                    builder.text(&meta_line).lf();
                    if classic_customer_layout {
                        // Screenshot-2 structure: explicit separator after order meta.
                        emit_rule(&mut builder, width, style.profile.block_rule);
                    } else {
                        // Legacy classic spacing (kitchen/report paths unchanged).
                        builder.lf();
                    }
                }
            }
            // Classic only: table/customer/phone as bold-label pairs
            // (Modern handles these in the meta-grid above)
            if !style.modern {
                if let Some(table) = doc
                    .table_number
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let table_label = receipt_label(lang, "Table");
                    builder
                        .bold(true)
                        .text(&format!("{table_label}:"))
                        .bold(false)
                        .text(&format!(" {table}"))
                        .lf();
                }
                if let Some(customer) = doc
                    .customer_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    let customer_label = receipt_label(lang, "Customer");
                    builder
                        .bold(true)
                        .text(&format!("{customer_label}:"))
                        .bold(false)
                        .text(&format!(" {customer}"))
                        .lf();
                }
                if let Some(phone) = doc
                    .customer_phone
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    if !render_delivery_block {
                        let phone_label = receipt_label(lang, "Phone");
                        builder
                            .bold(true)
                            .text(&format!("{phone_label}:"))
                            .bold(false)
                            .text(&format!(" {phone}"))
                            .lf();
                    }
                }
            }
            if render_delivery_block {
                emit_section_header(&mut builder, receipt_label(lang, "DELIVERY"), style, width);
                if let Some(driver_name) = doc
                    .driver_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(
                            &mut builder,
                            receipt_label(lang, "Driver"),
                            driver_name,
                            width,
                        );
                    } else {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, "Driver"),
                            driver_name,
                            width,
                        );
                    }
                }
                if let Some(address) = doc
                    .delivery_address
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(
                            &mut builder,
                            receipt_label(lang, "Address"),
                            address,
                            width,
                        );
                    } else {
                        emit_pair(&mut builder, receipt_label(lang, "Address"), address, width);
                    }
                }
                if let Some(phone) = doc
                    .customer_phone
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(&mut builder, receipt_label(lang, "Phone"), phone, width);
                    } else {
                        emit_pair(&mut builder, receipt_label(lang, "Phone"), phone, width);
                    }
                }
                if let Some(city) = doc
                    .delivery_city
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(&mut builder, receipt_label(lang, "City"), city, width);
                    } else {
                        emit_pair(&mut builder, receipt_label(lang, "City"), city, width);
                    }
                }
                if let Some(postal_code) = doc
                    .delivery_postal_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(
                            &mut builder,
                            receipt_label(lang, "Postal Code"),
                            postal_code,
                            width,
                        );
                    } else {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, "Postal Code"),
                            postal_code,
                            width,
                        );
                    }
                }
                if let Some(floor) = doc
                    .delivery_floor
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(&mut builder, receipt_label(lang, "Floor"), floor, width);
                    } else {
                        emit_pair(&mut builder, receipt_label(lang, "Floor"), floor, width);
                    }
                }
                if let Some(name_on_ringer) = doc
                    .name_on_ringer
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    if style.modern {
                        emit_pair_bold(
                            &mut builder,
                            receipt_label(lang, "Name on ringer"),
                            name_on_ringer,
                            width,
                        );
                    } else {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, "Name on ringer"),
                            name_on_ringer,
                            width,
                        );
                    }
                }
            }
            if doc.platform_comment_note_count.is_some() {
                emit_platform_order_notes(&mut builder, doc, lang, width);
            }
            let order_notes = order_notes_after_platform_comment(doc, lang);
            for note in &order_notes {
                builder.underline(1);
                emit_wrapped(
                    &mut builder,
                    &format!("{}: {note}", receipt_label(lang, "Note")),
                    width,
                );
                builder.underline(0);
            }
            if !order_notes.is_empty() && !style.modern {
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            // Section header: modern uses "Order" (ΠΑΡΑΓΓΕΛΙΑ), classic uses "ITEMS" (ΕΙΔΗ)
            let items_label = if style.modern {
                receipt_label(lang, "Order")
            } else {
                receipt_label(lang, "ITEMS")
            };
            emit_section_header(&mut builder, items_label, style, width);
            if doc.items.is_empty() {
                builder.text(receipt_label(lang, "No items")).lf();
            } else {
                for item in &doc.items {
                    if let Some(cat_line) = category_line(lang, item) {
                        builder.bold(true);
                        emit_wrapped(&mut builder, &cat_line, width);
                        builder.bold(false);
                    }
                    let item_price = if style.profile.currency_on_all {
                        receipt_item_amount(
                            item,
                            money_with_currency_locale(item.total, cur, comma),
                        )
                    } else {
                        receipt_item_amount(item, money_locale(item.total, comma))
                    };
                    let qty_sep = if style.modern { "\u{00D7} " } else { " x " };
                    emit_item_line(
                        &mut builder,
                        &format!("{}{}{}", qty(item.quantity), qty_sep, item.name),
                        &item_price,
                        width,
                        style,
                    );
                    emit_item_customizations_escpos(
                        &mut builder,
                        item,
                        width,
                        lang,
                        !doc.kiosk_slip,
                    );
                    if let Some(note) = item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        if !doc.kiosk_slip {
                            builder.underline(1);
                        }
                        emit_wrapped(
                            &mut builder,
                            &format!("  {}", item_note_display(lang, note, doc.kiosk_slip)),
                            width,
                        );
                        if !doc.kiosk_slip {
                            builder.underline(0);
                        }
                    }
                }
            }
            if style.modern {
                // Modern: dash rule before totals (matches HTML <hr>)
                emit_rule(&mut builder, width, '-');
            } else {
                // Classic: rule before totals
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            for legend in &doc.vat_legend {
                emit_wrapped(&mut builder, legend, width);
            }
            for (idx, total) in doc.totals.iter().enumerate() {
                let raw_label = total_label_text(lang, total);
                // Classic: append colon to totals labels (Υποσύνολο: / ΣΥΝΟΛΟ:)
                let label_with_colon;
                let label = if !style.modern {
                    label_with_colon = format!("{}:", raw_label);
                    label_with_colon.as_str()
                } else {
                    raw_label.as_str()
                };
                if total.emphasize {
                    if !style.modern && !classic_customer_layout {
                        // Classic: rule before ΣΥΝΟΛΟ
                        emit_rule(&mut builder, width, style.profile.block_rule);
                    }
                    // Emphasized totals (ΣΥΝΟΛΟ) — bold + large, with currency
                    builder.bold(true);
                    if can_scale_text(style) {
                        if style.modern {
                            builder.double_height();
                        } else {
                            builder.text_size(2, 4);
                        }
                    }
                    emit_pair(
                        &mut builder,
                        label,
                        &money_with_currency_locale(total.amount, cur, comma),
                        width,
                    );
                    if can_scale_text(style) {
                        if style.modern {
                            builder.normal_size();
                        } else {
                            builder.text_size(2, 2);
                        }
                    }
                    builder.bold(false);
                    if !style.modern {
                        if classic_customer_layout {
                            // Classic customer text fallback: single rule after TOTAL.
                            emit_rule(&mut builder, width, style.profile.block_rule);
                        } else {
                            // Classic: rule after ΣΥΝΟΛΟ
                            emit_rule(&mut builder, width, style.profile.block_rule);
                        }
                    }
                    continue;
                }
                // Non-emphasized totals (e.g. Υποσύνολο) never show currency symbol
                let total_amount = money_locale(total.amount, comma);
                if total.label == "Driver tip" {
                    builder.with_platform_text(|builder| {
                        emit_pair(builder, label, &total_amount, width)
                    });
                } else {
                    emit_pair(&mut builder, label, &total_amount, width);
                }
                if !style.modern {
                    if classic_customer_layout {
                        let next_is_emphasized = doc
                            .totals
                            .get(idx + 1)
                            .map(|line| line.emphasize)
                            .unwrap_or(false);
                        if next_is_emphasized {
                            // Classic customer text fallback: single rule before TOTAL.
                            emit_rule(&mut builder, width, style.profile.block_rule);
                        } else if idx + 1 == doc.totals.len() {
                            emit_rule(&mut builder, width, style.profile.block_rule);
                        }
                    } else {
                        // Legacy classic: rule after each non-emphasized total
                        emit_rule(&mut builder, width, style.profile.block_rule);
                    }
                }
            }
            if style.modern {
                // Modern: dash rule separator before payments
                emit_rule(&mut builder, width, '-');
            }
            let delivery_method_only_payment = method_only_payment_label(doc, lang);
            if let Some(method_label) = delivery_method_only_payment.as_deref() {
                builder
                    .center()
                    .bold(true)
                    .text(method_label)
                    .lf()
                    .bold(false)
                    .left();
            } else {
                if doc.payments.is_empty() {
                    builder
                        .text(receipt_label(lang, "No payment recorded"))
                        .lf();
                } else {
                    for payment in &doc.payments {
                        let raw_pay_label = receipt_label(lang, &payment.label);
                        // Classic: append colon to payment labels (Μετρητά: / Ρέστα:)
                        let pay_label_colon;
                        let label = if !style.modern {
                            pay_label_colon = format!("{}:", raw_pay_label);
                            pay_label_colon.as_str()
                        } else {
                            raw_pay_label
                        };
                        if payment_amount_unknown(payment) {
                            builder
                                .center()
                                .bold(true)
                                .text(label)
                                .lf()
                                .bold(false)
                                .left();
                            continue;
                        }
                        let is_change = payment.label == "Change";
                        if is_change {
                            emit_pair(
                                &mut builder,
                                label,
                                &money_locale(payment.amount, comma),
                                width,
                            );
                        } else {
                            let pay_amount = if style.profile.currency_on_all {
                                money_with_currency_locale(payment.amount, cur, comma)
                            } else {
                                money_locale(payment.amount, comma)
                            };
                            emit_pair(&mut builder, label, &pay_amount, width);
                        }
                    }
                }
                if let Some(masked) = doc
                    .masked_card
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair(&mut builder, receipt_label(lang, "Card"), masked, width);
                }
            }
            if !doc.adjustments.is_empty() {
                emit_section_header(
                    &mut builder,
                    receipt_label(lang, "ADJUSTMENTS"),
                    style,
                    width,
                );
                for adjustment in &doc.adjustments {
                    let label = receipt_label(lang, &adjustment.label);
                    emit_pair(
                        &mut builder,
                        label,
                        &format!("-{}", money_locale(adjustment.amount, comma)),
                        width,
                    );
                }
            }
            if cfg.show_qr_code {
                if let Some(qr) = cfg
                    .qr_data
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    builder.center().qr(qr).lf().left();
                }
            }
        }
        ReceiptDocument::RepairIntake(doc) => {
            let label = |key: &'static str| receipt_label(lang, key);
            builder.center().bold(true).reverse(true);
            emit_centered_wrapped(&mut builder, label("NOT A FISCAL RECEIPT"), width);
            builder.reverse(false).bold(false).left();
            emit_rule(&mut builder, width, '-');
            builder.bold(true);
            emit_centered_wrapped(&mut builder, label("REPAIR INTAKE"), width);
            builder.bold(false).left();
            emit_pair(&mut builder, label("Repair"), &doc.repair_number, width);
            if let Some(value) = doc
                .customer_display_name
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                emit_pair(&mut builder, label("Customer"), value, width);
            }
            emit_pair(&mut builder, label("Device"), &doc.safe_device_label, width);
            if let Some(value) = doc
                .masked_identifier
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                emit_pair(&mut builder, label("Identifier"), value, width);
            }
            emit_pair(
                &mut builder,
                label("Received on"),
                &format_datetime_human(&doc.received_at, cfg.store_time_zone),
                width,
            );
            if let Some(value) = doc
                .due_at
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                emit_pair(
                    &mut builder,
                    label("Due"),
                    &format_datetime_human(value, cfg.store_time_zone),
                    width,
                );
            }
            emit_pair(&mut builder, label("Branch"), &doc.branch_name, width);
            if let Some(value) = doc
                .branch_contact
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                emit_pair(&mut builder, label("Contact"), value, width);
            }
            emit_rule(&mut builder, width, '-');
            builder
                .center()
                .qr(&format!("repair:{}", doc.repair_id))
                .lf()
                .left();
        }
        ReceiptDocument::RepairLabel(doc) => {
            builder.center().bold(true).reverse(true);
            emit_centered_wrapped(
                &mut builder,
                receipt_label(lang, "NOT A FISCAL RECEIPT"),
                width,
            );
            builder.reverse(false).bold(false).left();
            builder
                .center()
                .bold(true)
                .text(&doc.repair_number)
                .lf()
                .bold(false);
            emit_centered_wrapped(&mut builder, &doc.safe_device_label, width);
            if let Some(value) = doc
                .masked_identifier
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                emit_centered_wrapped(&mut builder, value, width);
            }
            builder.qr(&format!("repair:{}", doc.repair_id)).lf().left();
        }
        ReceiptDocument::SaleInvoice(doc) => {
            builder.left();
            for row in &doc.rows {
                match row {
                    SaleInvoiceRow::Title { text } => {
                        // The layout's own text size stays (classic prints 2x2 at half width).
                        builder.center().bold(true);
                        emit_centered_wrapped(&mut builder, text, width);
                        builder.bold(false).left();
                    }
                    SaleInvoiceRow::Center { text, bold } => {
                        builder.center().bold(*bold);
                        emit_centered_wrapped(&mut builder, text, width);
                        builder.bold(false).left();
                    }
                    SaleInvoiceRow::Text { text, bold } => {
                        builder.bold(*bold);
                        emit_wrapped(&mut builder, text, width);
                        builder.bold(false);
                    }
                    SaleInvoiceRow::Pair { label, value, bold } => {
                        if *bold {
                            emit_pair_bold(&mut builder, label, value, width);
                        } else {
                            emit_pair(&mut builder, label, value, width);
                        }
                    }
                    SaleInvoiceRow::Rule => emit_rule(&mut builder, width, '-'),
                }
            }
        }
        ReceiptDocument::KitchenTicket(doc) => {
            let title = receipt_label(lang, "KITCHEN TICKET");
            let display_date = format_datetime_human(&doc.created_at, cfg.store_time_zone);
            let order_type_display = translate_order_type(lang, &doc.order_type);
            if style.modern {
                builder.center();
                if style.profile.strong_headers {
                    builder.bold(true);
                }
                emit_banner(&mut builder, width, style.profile.block_rule, title);
                builder
                    .text(&format!(
                        "{} #{}",
                        receipt_label(lang, "Order"),
                        doc.order_number
                    ))
                    .lf()
                    .text(&format!(
                        "{}: {}",
                        receipt_label(lang, "Type"),
                        order_type_display
                    ))
                    .lf();
                if style.profile.strong_headers {
                    builder.bold(false);
                }
                builder
                    .text(&format!(
                        "{}: {}",
                        receipt_label(lang, "Date"),
                        display_date
                    ))
                    .lf()
                    .left();
                emit_rule(&mut builder, width, style.profile.block_rule);
            } else {
                builder
                    .center()
                    .bold(true)
                    .text(title)
                    .lf()
                    .bold(false)
                    .left();
                emit_pair_bold(
                    &mut builder,
                    receipt_label(lang, "Order"),
                    &format!("#{}", doc.order_number),
                    width,
                );
                emit_pair_bold(
                    &mut builder,
                    receipt_label(lang, "Type"),
                    &order_type_display,
                    width,
                );
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Date"),
                    &display_date,
                    width,
                );
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            if let Some(table) = doc
                .table_number
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                emit_pair(&mut builder, receipt_label(lang, "Table"), table, width);
            }
            if let Some(customer) = doc
                .customer_name
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Customer"),
                    customer,
                    width,
                );
            }
            if let Some(phone) = doc
                .customer_phone
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                let is_delivery = doc.order_type.trim().eq_ignore_ascii_case("delivery");
                if is_delivery {
                    emit_pair_bold(&mut builder, receipt_label(lang, "Phone"), phone, width);
                } else {
                    emit_pair(&mut builder, receipt_label(lang, "Phone"), phone, width);
                }
            }
            // Delivery block
            let is_delivery = doc.order_type.trim().eq_ignore_ascii_case("delivery");
            if is_delivery {
                emit_section_header(&mut builder, receipt_label(lang, "DELIVERY"), style, width);
                // Driver first (bold value)
                if let Some(driver_name) = doc
                    .driver_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair_bold(
                        &mut builder,
                        receipt_label(lang, "Driver"),
                        driver_name,
                        width,
                    );
                }
                // Address fields (bold values): Address → City → Postal → Floor → Ringer
                if let Some(address) = doc
                    .delivery_address
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair_bold(&mut builder, receipt_label(lang, "Address"), address, width);
                }
                if let Some(city) = doc
                    .delivery_city
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair_bold(&mut builder, receipt_label(lang, "City"), city, width);
                }
                if let Some(postal_code) = doc
                    .delivery_postal_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair_bold(
                        &mut builder,
                        receipt_label(lang, "Postal"),
                        postal_code,
                        width,
                    );
                }
                if let Some(floor) = doc
                    .delivery_floor
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair_bold(&mut builder, receipt_label(lang, "Floor"), floor, width);
                }
                if let Some(name_on_ringer) = doc
                    .name_on_ringer
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    emit_pair_bold(
                        &mut builder,
                        receipt_label(lang, "Ringer"),
                        name_on_ringer,
                        width,
                    );
                }
            }
            if doc.preserve_box_customer_notes {
                for line in doc
                    .special_instructions
                    .as_deref()
                    .unwrap_or_default()
                    .lines()
                {
                    emit_wrapped(&mut builder, line, width);
                }
            }
            emit_section_header(&mut builder, receipt_label(lang, "ITEMS"), style, width);
            if doc.items.is_empty() {
                builder.text(receipt_label(lang, "No items")).lf();
            } else {
                for item in &doc.items {
                    if let Some(cat_line) = category_line(lang, item) {
                        builder.bold(true);
                        emit_wrapped(&mut builder, &cat_line, width);
                        builder.bold(false);
                    }
                    emit_item_text(
                        &mut builder,
                        &format!("{} x {}", qty(item.quantity), item.name),
                        width,
                        style,
                    );
                    emit_item_customizations_escpos(&mut builder, item, width, lang, true);
                    if let Some(note) = item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        builder.underline(1);
                        emit_wrapped(
                            &mut builder,
                            &format!("  {}: {note}", receipt_label(lang, "Note")),
                            width,
                        );
                        builder.underline(0);
                    }
                }
            }
        }
        ReceiptDocument::DeliverySlip(doc) => {
            let cur = cfg.currency_symbol.as_str();
            let display_date = format_datetime_human(&doc.created_at, cfg.store_time_zone);
            let slip_title = receipt_label(lang, "DELIVERY SLIP");
            let order_type_display = translate_order_type(lang, &doc.order_type);
            if style.modern {
                builder.center();
                if style.profile.strong_headers {
                    builder.bold(true);
                }
                emit_banner(&mut builder, width, style.profile.block_rule, slip_title);
                builder
                    .text(&format!(
                        "{} #{}",
                        receipt_label(lang, "Order"),
                        doc.order_number
                    ))
                    .lf()
                    .text(&format!(
                        "{}: {}",
                        receipt_label(lang, "Type"),
                        order_type_display
                    ))
                    .lf();
                if style.profile.strong_headers {
                    builder.bold(false);
                }
                builder
                    .text(&format!(
                        "{}: {}",
                        receipt_label(lang, "Date"),
                        display_date
                    ))
                    .lf()
                    .left();
                emit_rule(&mut builder, width, style.profile.block_rule);
                for _ in 0..style.profile.focus_spacing_lines {
                    builder.lf();
                }
            } else {
                builder
                    .center()
                    .bold(true)
                    .text(slip_title)
                    .lf()
                    .bold(false)
                    .left();
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Order"),
                    &format!("#{}", doc.order_number),
                    width,
                );
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Type"),
                    &order_type_display,
                    width,
                );
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Date"),
                    &display_date,
                    width,
                );
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            // Driver/customer/address info (deterministic order + placeholder fallback).
            for (label, value) in delivery_slip_info_lines(doc, lang) {
                emit_pair_bold(&mut builder, &label, &value, width);
            }
            if doc.platform_comment_note_count.is_some() {
                emit_platform_order_notes(&mut builder, doc, lang, width);
            }
            let order_notes = order_notes_after_platform_comment(doc, lang);
            for note in &order_notes {
                builder.underline(1);
                emit_wrapped(
                    &mut builder,
                    &format!("{}: {note}", receipt_label(lang, "Note")),
                    width,
                );
                builder.underline(0);
            }
            if !order_notes.is_empty() {
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            // Items
            emit_section_header(&mut builder, receipt_label(lang, "ITEMS"), style, width);
            if doc.items.is_empty() {
                builder.text(receipt_label(lang, "No items")).lf();
            } else {
                for item in &doc.items {
                    if let Some(cat_line) = category_line(lang, item) {
                        builder.bold(true);
                        emit_wrapped(&mut builder, &cat_line, width);
                        builder.bold(false);
                    }
                    let price = receipt_item_amount(
                        item,
                        money_with_currency_locale(item.total, cur, comma),
                    );
                    emit_item_line(&mut builder, &item.name, &price, width, style);
                    emit_item_customizations_escpos(
                        &mut builder,
                        item,
                        width,
                        lang,
                        !doc.kiosk_slip,
                    );
                    if let Some(note) = item
                        .note
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        builder.underline(1);
                        emit_wrapped(
                            &mut builder,
                            &format!("  {}: {note}", receipt_label(lang, "Note")),
                            width,
                        );
                        builder.underline(0);
                    }
                }
            }
            // Totals
            emit_section_header(&mut builder, receipt_label(lang, "TOTALS"), style, width);
            if style.profile.framed_totals {
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            for legend in &doc.vat_legend {
                emit_wrapped(&mut builder, legend, width);
            }
            for total in &doc.totals {
                let label_text = total_label_text(lang, total);
                let val = money_with_currency_locale(total.amount, cur, comma);
                if total.emphasize {
                    builder.bold(true);
                    emit_pair(&mut builder, &label_text, &val, width);
                    builder.bold(false);
                    if style.profile.framed_totals {
                        emit_rule(&mut builder, width, style.profile.block_rule);
                    }
                } else if total.label == "Driver tip" {
                    builder
                        .with_platform_text(|builder| emit_pair(builder, &label_text, &val, width));
                } else {
                    emit_pair(&mut builder, &label_text, &val, width);
                }
            }
            let delivery_method_only_payment = method_only_payment_label(doc, lang);
            if delivery_method_only_payment.is_some()
                || !doc.payments.is_empty()
                || doc
                    .masked_card
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|value| !value.is_empty())
            {
                emit_rule(&mut builder, width, style.profile.block_rule);
            }
            if let Some(method_label) = delivery_method_only_payment.as_deref() {
                builder
                    .center()
                    .bold(true)
                    .text(method_label)
                    .lf()
                    .bold(false)
                    .left();
            } else {
                for payment in &doc.payments {
                    let raw_pay_label = receipt_label(lang, &payment.label);
                    let pay_label_colon;
                    let label = if !style.modern {
                        pay_label_colon = format!("{}:", raw_pay_label);
                        pay_label_colon.as_str()
                    } else {
                        raw_pay_label
                    };
                    if payment_amount_unknown(payment) {
                        builder
                            .center()
                            .bold(true)
                            .text(label)
                            .lf()
                            .bold(false)
                            .left();
                        continue;
                    }
                    let pay_amount = if style.profile.currency_on_all {
                        money_with_currency_locale(payment.amount, cur, comma)
                    } else {
                        money_locale(payment.amount, comma)
                    };
                    emit_pair(&mut builder, label, &pay_amount, width);
                }
                if let Some(masked) = doc
                    .masked_card
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    emit_pair(&mut builder, receipt_label(lang, "Card"), masked, width);
                }
            }
        }
        ReceiptDocument::ShiftCheckout(doc) => {
            builder
                .center()
                .bold(true)
                .text(receipt_label(lang, "SHIFT CHECKOUT"))
                .lf()
                .bold(false)
                .left();
            emit_pair(
                &mut builder,
                receipt_label(lang, "Role"),
                &receipt_role_text(lang, &doc.role_type),
                width,
            );
            emit_pair(
                &mut builder,
                receipt_label(lang, "Staff"),
                &doc.staff_name,
                width,
            );
            if !should_render_minimal_shift_checkout(doc) {
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Currency"),
                    cfg.currency_symbol.trim(),
                    width,
                );
                if let Some(terminal_name) = non_empty_receipt_value(&doc.terminal_name) {
                    emit_pair(
                        &mut builder,
                        receipt_label(lang, "Terminal"),
                        terminal_name,
                        width,
                    );
                }
            }
            emit_pair(
                &mut builder,
                receipt_label(lang, "Check-in"),
                &format_datetime_human(&doc.check_in, cfg.store_time_zone),
                width,
            );
            emit_pair(
                &mut builder,
                receipt_label(lang, "Check-out"),
                &format_datetime_human(&doc.check_out, cfg.store_time_zone),
                width,
            );
            if !should_render_minimal_shift_checkout(doc) {
                if should_render_shift_checkout_driver_summary(doc) {
                    for row in driver_checkout_rows(&shift_checkout_driver_figures(doc)) {
                        if row.label_key == "Tips kept" && !doc.driver_kept_tip_lines.is_empty() {
                            builder.with_bold(|builder| {
                                emit_wrapped(builder, receipt_label(lang, "Tips kept"), width)
                            });
                            for line in &doc.driver_kept_tip_lines {
                                emit_pair(
                                    &mut builder,
                                    &driver_kept_tip_label(lang, line),
                                    &money_locale(line.amount, comma),
                                    width,
                                );
                            }
                            emit_pair_bold(
                                &mut builder,
                                receipt_label(lang, "TOTAL"),
                                &row.format(|amount| money_locale(amount, comma)),
                                width,
                            );
                            continue;
                        }
                        if row.strength == RowStrength::Total {
                            emit_rule(&mut builder, width, '-');
                        }
                        emit_driver_checkout_row(&mut builder, lang, &row, comma, width);
                    }

                    if !doc.driver_deliveries.is_empty() {
                        builder.lf();
                        builder
                            .center()
                            .bold(true)
                            .text(receipt_label(lang, "DELIVERIES"))
                            .lf()
                            .bold(false)
                            .left();
                        emit_rule(&mut builder, width, '-');
                        for d in &doc.driver_deliveries {
                            let label = driver_delivery_label(d);
                            let value = format!(
                                "{} {}",
                                money_locale(d.total_amount, comma),
                                driver_payment_marker(lang, &d.payment_method)
                            );
                            emit_pair(&mut builder, &label, &value, width);
                        }
                        emit_rule(&mut builder, width, '-');
                    }
                } else {
                    for (label, amount) in
                        waiter_checkout_tip_rows(lang, doc.waiter_kept_tips.as_ref())
                    {
                        emit_pair(&mut builder, &label, &money_locale(amount, comma), width);
                    }
                    for row in shift_checkout_summary_rows(doc) {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, row.label_key),
                            &row.format(|amount| money_locale(amount, comma)),
                            width,
                        );
                    }
                    if let Some(gift_close) = doc.gift_close.as_ref() {
                        emit_gift_close_rows(
                            &mut builder,
                            gift_close_rows(gift_close, comma, cfg.store_time_zone),
                            lang,
                            width,
                        );
                    } else {
                        for row in shift_checkout_drawer_rows(doc) {
                            emit_pair(
                                &mut builder,
                                receipt_label(lang, row.label_key),
                                &row.format(|amount| money_locale(amount, comma)),
                                width,
                            );
                        }
                        if let Some(expected) = doc.expected_amount {
                            emit_rule(&mut builder, width, '-');
                            emit_pair_bold(
                                &mut builder,
                                receipt_label(lang, "Expected In Drawer"),
                                &money_locale(expected, comma),
                                width,
                            );
                        }
                    }
                    if should_render_shift_checkout_cashier_summary(doc) {
                        if !doc.staff_payout_lines.is_empty() {
                            emit_rule(&mut builder, width, '-');
                            builder
                                .bold(true)
                                .text(receipt_label(lang, "STAFF PAYOUTS"))
                                .lf()
                                .bold(false);
                            for payout in &doc.staff_payout_lines {
                                let role_label = receipt_role_text(lang, &payout.role_type);
                                let label = format!("{} ({})", payout.staff_name, role_label);
                                emit_pair(
                                    &mut builder,
                                    &label,
                                    &format!("-{}", money_locale(payout.amount, comma)),
                                    width,
                                );
                            }
                        }
                        if !doc.expense_lines.is_empty() {
                            emit_rule(&mut builder, width, '-');
                            builder
                                .bold(true)
                                .text(receipt_label(lang, "EXPENSES"))
                                .lf()
                                .bold(false);
                            for expense in &doc.expense_lines {
                                emit_pair(
                                    &mut builder,
                                    z_report_expense_reason(lang, &expense.reason),
                                    &format!("-{}", money_locale(expense.amount, comma)),
                                    width,
                                );
                            }
                            emit_pair_bold(
                                &mut builder,
                                receipt_label(lang, "Total Expenses"),
                                &format!("-{}", money_locale(doc.total_expenses, comma)),
                                width,
                            );
                        }
                    }
                }
                if let Some(tips_received) = shift_checkout_tips_row(doc) {
                    emit_pair(
                        &mut builder,
                        receipt_label(lang, "Tips Received"),
                        &money_locale(tips_received, comma),
                        width,
                    );
                }
            }
        }
        ReceiptDocument::ZReport(doc) => {
            let sections = z_report_sections(doc);
            let visible_staff = z_report_visible_staff(doc);
            builder
                .center()
                .bold(true)
                .text(receipt_label(lang, "Z REPORT"))
                .lf()
                .bold(false)
                .left();
            if doc.pending_upload {
                builder.center().bold(true);
                emit_wrapped(
                    &mut builder,
                    receipt_label(lang, Z_PENDING_UPLOAD_LABEL),
                    width,
                );
                builder.bold(false).left();
            }
            emit_pair(
                &mut builder,
                receipt_label(lang, "Currency"),
                cfg.currency_symbol.trim(),
                width,
            );
            emit_pair(
                &mut builder,
                receipt_label(lang, "Date"),
                &doc.report_date,
                width,
            );
            emit_pair(
                &mut builder,
                receipt_label(lang, "Generated"),
                &format_datetime_human(&doc.generated_at, cfg.store_time_zone),
                width,
            );
            if let Some((label, value)) = z_report_shift_line(doc, lang) {
                emit_pair(&mut builder, &label, &value, width);
            }
            for line in z_report_late_line(doc, lang)
                .into_iter()
                .chain(repair_checked_line(doc, lang))
            {
                emit_wrapped(&mut builder, &line, width);
            }
            if let Some(terminal_name) = non_empty_receipt_value(&doc.terminal_name) {
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Terminal"),
                    terminal_name,
                    width,
                );
            }
            emit_rule(&mut builder, width, '-');

            // --- Sales summary ---
            builder
                .bold(true)
                .text(receipt_label(lang, "SALES"))
                .lf()
                .bold(false);
            emit_pair(
                &mut builder,
                receipt_label(lang, "Orders"),
                &doc.total_orders.to_string(),
                width,
            );
            // Gross - deductions = Net, then "Of which VAT" and tips, each
            // optional line only when non-zero (founder, 13 and 14/10/2026).
            for (label_key, amount, sign) in z_report_sales_lines(doc) {
                emit_pair(
                    &mut builder,
                    receipt_label(lang, label_key),
                    &format_z_sales_amount(amount, sign, |value| money_locale(value, comma)),
                    width,
                );
            }
            emit_rule(&mut builder, width, '-');

            for (label, amount) in z_report_vat_lines(doc, lang, |v| money_locale(v, comma)) {
                emit_pair(&mut builder, &label, &amount, width);
            }
            emit_rule(&mut builder, width, '-');

            // --- Order breakdown ---
            let order_type_rows = z_report_order_type_rows(doc);
            if !order_type_rows.is_empty() {
                builder
                    .bold(true)
                    .text(receipt_label(lang, "ORDER BREAKDOWN"))
                    .lf()
                    .bold(false);
                for (label_key, count, amount) in order_type_rows {
                    emit_pair(
                        &mut builder,
                        &format!("{} ({})", receipt_label(lang, label_key), count),
                        &money_locale(amount, comma),
                        width,
                    );
                }
                emit_rule(&mut builder, width, '-');
            }

            // --- Staff details ---
            if !visible_staff.is_empty() {
                emit_rule(&mut builder, width, '-');
                builder
                    .center()
                    .bold(true)
                    .text(receipt_label(lang, "STAFF"))
                    .lf()
                    .bold(false)
                    .left();
                for staff in &visible_staff {
                    let role_label = receipt_role_text(lang, &staff.role);
                    builder
                        .bold(true)
                        .text(&format!("{} ({})", staff.name, role_label))
                        .lf()
                        .bold(false);
                    let ci_display = staff
                        .check_in
                        .as_deref()
                        .and_then(|value| format_time_hm(value, cfg.store_time_zone))
                        .unwrap_or_else(|| "--:--".to_string());
                    let co_display = staff
                        .check_out
                        .as_deref()
                        .and_then(|value| format_time_hm(value, cfg.store_time_zone))
                        .unwrap_or_else(|| "--:--".to_string());
                    let time_range = format!("{} - {}", ci_display, co_display);
                    builder.text(&format!("  {}", time_range)).lf();
                    if has_print_money(staff.staff_payment) {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, "Payout"),
                            &money_locale(staff.staff_payment, comma),
                            width,
                        );
                    }
                    if let Some(checkout) = &staff.driver_checkout {
                        for row in driver_checkout_rows(checkout) {
                            emit_driver_checkout_row(&mut builder, lang, &row, comma, width);
                        }
                        continue;
                    }
                    for (label, amount) in z_report_shift_tip_rows(staff) {
                        let translated = receipt_label(lang, label);
                        let with_colon = format!("{translated}:");
                        emit_pair(
                            &mut builder,
                            if label == "Tips Received" {
                                translated
                            } else {
                                &with_colon
                            },
                            &money_locale(amount, comma),
                            width,
                        );
                    }
                    if has_print_money(staff.opening_cash) {
                        emit_pair(
                            &mut builder,
                            receipt_label(lang, "Starting"),
                            &money_locale(staff.opening_cash, comma),
                            width,
                        );
                    }
                    emit_pair(
                        &mut builder,
                        receipt_label(lang, "Orders"),
                        &staff.order_count.to_string(),
                        width,
                    );
                    if let Some(collections) = &staff.net_collections {
                        for (index, row) in net_collections_rows(collections).iter().enumerate() {
                            let value = row.format(|amount| money_locale(amount, comma));
                            if index == 0 {
                                emit_pair_bold(
                                    &mut builder,
                                    receipt_label(lang, row.label_key),
                                    &value,
                                    width,
                                );
                            } else {
                                emit_pair(
                                    &mut builder,
                                    receipt_label(lang, row.label_key),
                                    &value,
                                    width,
                                );
                            }
                        }
                    } else {
                        for (label_key, amount) in
                            [("Cash", staff.cash_amount), ("Card", staff.card_amount)]
                        {
                            if has_print_money(amount) {
                                emit_pair(
                                    &mut builder,
                                    receipt_label(lang, label_key),
                                    &money_locale(amount, comma),
                                    width,
                                );
                            }
                        }
                        if has_print_money(staff.twint_amount) {
                            emit_pair(
                                &mut builder,
                                "TWINT",
                                &money_locale(staff.twint_amount, comma),
                                width,
                            );
                        }
                        emit_pair_bold(
                            &mut builder,
                            receipt_label(lang, "TOTAL"),
                            &money_locale(z_report_staff_payment_total(staff), comma),
                            width,
                        );
                    }
                }
            }

            // --- Phone shifts of the unit (founder rule 13/10/2026) ---
            if !doc.phone_shifts.is_empty() {
                emit_rule(&mut builder, width, '-');
                builder
                    .center()
                    .bold(true)
                    .text(receipt_label(lang, "PHONE SHIFTS"))
                    .lf()
                    .bold(false)
                    .left();
                let phone_money = |amount: f64| money_locale(amount, comma);
                for shift in &doc.phone_shifts {
                    let (title, rows) = z_report_phone_shift_rows(lang, shift, &phone_money);
                    builder.bold(true).text(&title).lf().bold(false);
                    builder
                        .text(&format!(
                            "  {}",
                            z_report_phone_shift_time_range(shift, cfg.store_time_zone)
                        ))
                        .lf();
                    for (label, value) in rows {
                        emit_pair(&mut builder, &label, &value, width);
                    }
                }
            }

            // --- Expense analysis, including detailed staff payments ---
            if sections.expenses {
                emit_rule(&mut builder, width, '-');
                builder
                    .center()
                    .bold(true)
                    .text(receipt_label(lang, "EXPENSES"))
                    .lf()
                    .bold(false)
                    .left();
                for expense in &doc.expense_lines {
                    emit_pair(
                        &mut builder,
                        z_report_expense_reason(lang, &expense.reason),
                        &format!("-{}", money_locale(expense.amount, comma)),
                        width,
                    );
                }
                if !doc.staff_payment_lines.is_empty() || doc.staff_payments_total != 0.0 {
                    builder
                        .center()
                        .bold(true)
                        .text(receipt_label(lang, "STAFF PAYMENT"))
                        .lf()
                        .bold(false)
                        .left();
                    for payment in &doc.staff_payment_lines {
                        emit_pair(
                            &mut builder,
                            &z_report_staff_payment_detail_label(lang, payment),
                            &format!("-{}", money_locale(payment.amount, comma)),
                            width,
                        );
                        if !payment.reason.trim().is_empty() {
                            emit_pair(
                                &mut builder,
                                receipt_label(lang, "Note"),
                                payment.reason.trim(),
                                width,
                            );
                        }
                    }
                }
                emit_rule(&mut builder, width, '-');
                emit_pair_bold(
                    &mut builder,
                    receipt_label(lang, "Total Expenses"),
                    &format!(
                        "-{}",
                        money_locale(z_report_total_expenses_including_staff(doc), comma)
                    ),
                    width,
                );
            }

            if !doc.discarded_corrections.is_empty() {
                emit_rule(&mut builder, width, '-');
                builder
                    .center()
                    .bold(true)
                    .text(receipt_label(lang, "Discarded corrections without money"))
                    .lf()
                    .bold(false)
                    .left();
                for row in &doc.discarded_corrections {
                    emit_pair(
                        &mut builder,
                        &z_report_discarded_label(row, lang),
                        &money_locale(
                            row["amountCents"].as_i64().unwrap_or(0) as f64 / 100.0,
                            comma,
                        ),
                        width,
                    );
                }
            }

            // --- Tips by staff, after the staff payments (salon, 21/10/2026) ---
            let staff_tip_rows = z_report_staff_tip_rows(doc);
            if !staff_tip_rows.is_empty() {
                emit_rule(&mut builder, width, '-');
                builder
                    .center()
                    .bold(true)
                    .text(receipt_label(lang, "TIPS BY STAFF"))
                    .lf()
                    .bold(false)
                    .left();
                for tip in staff_tip_rows {
                    emit_pair(
                        &mut builder,
                        &tip.staff_name,
                        &money_locale(tip.amount, comma),
                        width,
                    );
                }
            }

            // --- Platforms (efood/wolt/...) ---
            // The text slip printed no platform section, so platform money
            // never reached it; the HTML and raster slips already show it.
            {
                let (platform_rows, platform_total) = z_report_platform_rows(doc, lang);
                if !platform_rows.is_empty() {
                    emit_rule(&mut builder, width, '-');
                    builder
                        .center()
                        .bold(true)
                        .text(receipt_label(lang, "PLATFORMS"))
                        .lf()
                        .bold(false)
                        .left();
                    for row in &platform_rows {
                        emit_pair(
                            &mut builder,
                            &row.label,
                            &money_locale(row.amount, comma),
                            width,
                        );
                    }
                    emit_rule(&mut builder, width, '-');
                    emit_pair_bold(
                        &mut builder,
                        receipt_label(lang, "Platforms Total"),
                        &money_locale(platform_total, comma),
                        width,
                    );
                }
            }

            // --- Cash drawer reconciliation (penultimate section) ---
            emit_rule(&mut builder, width, '-');
            builder
                .bold(true)
                .text(receipt_label(lang, "CASH DRAWER"))
                .lf()
                .bold(false);
            for row in z_report_drawer_equation_rows(doc) {
                let value =
                    format_drawer_equation_amount(row, |amount| money_locale(amount, comma));
                emit_pair(
                    &mut builder,
                    receipt_label(lang, row.label_key),
                    &value,
                    width,
                );
            }
            emit_gift_close_rows(
                &mut builder,
                z_report_gift_drawer_rows(doc, comma),
                lang,
                width,
            );
            emit_rule(&mut builder, width, '-');
            emit_pair(
                &mut builder,
                receipt_label(lang, "Expected In Drawer"),
                &money_locale(doc.expected_cash, comma),
                width,
            );
            emit_pair(
                &mut builder,
                receipt_label(lang, "Counted Cash"),
                &money_locale(doc.closing_cash, comma),
                width,
            );
            emit_pair_bold(
                &mut builder,
                receipt_label(lang, "Variance"),
                &signed_money(doc.cash_variance, |amount| money_locale(amount, comma)),
                width,
            );
            emit_z_report_gift_close_section(
                &mut builder,
                doc,
                lang,
                width,
                comma,
                cfg.store_time_zone,
            );

            // Ω4: the records a manager set aside, kept on this till.
            let not_on_server = z_report_not_on_server_rows(doc);
            if !not_on_server.is_empty() {
                emit_rule(&mut builder, width, '-');
                builder
                    .bold(true)
                    .text(receipt_label(lang, Z_NOT_ON_SERVER_LABEL))
                    .lf()
                    .bold(false);
                for (label_key, amount) in not_on_server {
                    emit_pair(
                        &mut builder,
                        receipt_label(lang, label_key),
                        &amount
                            .map(|value| money_locale(value, comma))
                            .unwrap_or_default(),
                        width,
                    );
                }
            }

            // --- Daily totals ---
            emit_rule(&mut builder, width, '=');
            builder
                .center()
                .bold(true)
                .text(receipt_label(lang, "TOTAL"))
                .lf()
                .bold(false)
                .left();
            emit_pair(
                &mut builder,
                receipt_label(lang, "Orders"),
                &doc.total_orders.to_string(),
                width,
            );
            for (label, amount) in z_report_payment_display_rows(doc, lang) {
                emit_pair(&mut builder, &label, &money_locale(amount, comma), width);
            }
            // The payment-level total, named as on the HTML and raster slips.
            if let Some(collected) = z_report_collected(doc) {
                emit_pair(
                    &mut builder,
                    receipt_label(lang, "Collected"),
                    &money_locale(collected, comma),
                    width,
                );
            }
            builder.bold(true);
            emit_pair(
                &mut builder,
                receipt_label(lang, "Net"),
                &money_locale(doc.net_sales, comma),
                width,
            );
            builder.bold(false);

            if cfg.show_qr_code {
                if let Some(qr) = cfg
                    .qr_data
                    .as_deref()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    builder.center().qr(qr).lf().left();
                }
            }
        }
    }

    let customer = matches!(
        document,
        ReceiptDocument::OrderReceipt(_) | ReceiptDocument::DeliverySlip(_)
    );
    let notice = receipt_label(lang, "NOT A FISCAL RECEIPT");
    if !matches!(
        document,
        ReceiptDocument::RepairIntake(_)
            | ReceiptDocument::RepairLabel(_)
            | ReceiptDocument::SaleInvoice(_)
    ) {
        if let Some(footer) = cfg
            .footer_text
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            builder.center();
            if style.modern {
                // Modern: spaced star separator + footer + closing star separator
                let star_line: String = "* ".repeat(width / 2).trim_end().to_string();
                builder.text(&star_line).lf();
                let translated = receipt_label(lang, footer);
                if customer {
                    builder.bold(false);
                    emit_centered_wrapped(&mut builder, notice, width);
                }
                emit_wrapped(&mut builder, translated, width);
                builder.text(&star_line).lf();
            } else {
                // Classic: dense asterisks + footer text (no sub-footer)
                // Map generic "Thank you" to the longer "Thank you preference" for Classic
                let footer_key = if footer == "Thank you" {
                    "Thank you preference"
                } else {
                    footer
                };
                let translated = receipt_label(lang, footer_key);
                if classic_customer_layout {
                    // Classic receipt v2.1: short top stars + long bottom stars.
                    let top_star_line = "*".repeat(14);
                    let bottom_star_line = "*".repeat(width.max(8));
                    emit_rule(&mut builder, width, style.profile.block_rule);
                    builder.lf();
                    builder.center().text(&top_star_line).lf();
                    builder.bold(false);
                    emit_centered_wrapped(&mut builder, notice, width);
                    emit_centered_wrapped(&mut builder, translated, width);
                    builder.left().text(&bottom_star_line).lf();
                } else {
                    builder.lf().lf();
                    let star_line = "*".repeat(14);
                    builder.text(&star_line).lf();
                    emit_wrapped(&mut builder, translated, width);
                }
            }
            builder.left();
        } else if customer {
            builder.bold(false);
            emit_centered_wrapped(&mut builder, notice, width);
            builder.left();
        }
    }
    if use_star_commands {
        // Star Line Mode: LF feed + ESC d 1 partial cut.
        // Star does not recognize GS V A and prints literal "VA" text.
        builder.lf().lf().lf().lf().star_cut();
    } else {
        builder.feed(4).cut();
    }

    EscPosRender {
        bytes: builder.build(),
        warnings,
        body_mode: EscPosBodyMode::Text,
    }
}

#[cfg(test)]
#[path = "receipt_renderer/box_tip_slip_goldens.rs"]
mod box_tip_slip_goldens;

#[cfg(test)]
mod tests {
    #[test]
    fn swiss_vat_number_heading_uses_store_country_and_receipt_language() {
        let number = "CHE-123.456.789 MWST";
        for (language, label) in [("de", "MWST-Nr."), ("fr", "N° TVA"), ("it", "IVA")] {
            let cfg = LayoutConfig {
                vat_country: Some("CH".into()),
                vat_number: Some(number.into()),
                language: language.into(),
                ..LayoutConfig::default()
            };
            let mut header = String::new();
            append_html_header_block(&mut header, &cfg, language, false, true);
            assert!(header.contains(&format!("{label} {number}")), "{header}");
        }
        let cfg = LayoutConfig {
            vat_country: Some("DE".into()),
            language: "de".into(),
            ..LayoutConfig::default()
        };
        assert_eq!(receipt_vat_number(&cfg, "DE123"), "USt-IdNr.: DE123");
    }

    use super::*;

    /// The rows shared/pos/sale-invoice.ts lays out, as the Windows job freezes them.
    fn sale_invoice_vector_doc() -> SaleInvoiceDoc {
        let vectors: serde_json::Value = serde_json::from_str(include_str!(
            "../../../shared/pos/__fixtures__/sale-invoice-vectors.json"
        ))
        .expect("sale invoice vectors");
        SaleInvoiceDoc {
            invoice_id: vectors["registeredRow"]["id"].as_str().unwrap().to_string(),
            invoice_number: vectors["registeredRow"]["invoice_number"]
                .as_str()
                .unwrap()
                .to_string(),
            rows: serde_json::from_value(vectors["registeredRows"].clone())
                .expect("the shared rows deserialize as SaleInvoiceRow"),
        }
    }

    #[test]
    fn sale_invoice_prints_the_shared_rows_without_the_receipt_header_or_footer() {
        let doc = normalize_sale_invoice_doc(&sale_invoice_vector_doc()).unwrap();
        assert_eq!(doc.rows.len(), 29);
        assert_eq!(
            doc.rows[19],
            SaleInvoiceRow::Text {
                text: "  Rabais -1.00".into(),
                bold: false
            },
            "an indented sub-row keeps its indentation"
        );
        let cfg = LayoutConfig {
            language: "fr".into(),
            organization_name: "LIVE SETTINGS NAME".into(),
            footer_text: Some("Merci de votre visite".into()),
            ..Default::default()
        };
        let document = ReceiptDocument::SaleInvoice(doc);
        let html = render_html(&document, &cfg);
        for expected in [
            "FACTURE",
            "2026-00001",
            "03.12.2026 10:55",
            "Dupont SA",
            "No TVA CHE-123.456.789 TVA",
            "A TVA 8.1%",
            "Payé CHF",
        ] {
            assert!(html.contains(&esc(expected)), "html lacks {expected}");
        }
        // The frozen store block prints, never the live settings header or footer.
        assert!(!html.contains("LIVE SETTINGS NAME"));
        assert!(!html.contains("Merci de votre visite"));
        let text = String::from_utf8_lossy(&render_escpos(&document, &cfg).bytes).to_string();
        for expected in ["2026-00001", "Dupont SA", "19.00", "20.00", "Lausanne"] {
            assert!(text.contains(expected), "ESC/POS lacks {expected}");
        }
        // The invoice number and the sale's date and time identify it; no raw order UUID is printed.
        assert!(text.contains("03.12.2026 10:55"));
        assert!(!text.contains("6f1d2c3b-0000-4000-8000-00000000b001"));
        assert!(!text.contains("A-12"));
        assert!(!text.contains("LIVE SETTINGS NAME"));
        assert!(!text.contains("Merci de votre visite"));
    }

    #[test]
    fn sale_invoice_refuses_a_document_it_cannot_print_safely() {
        let mut untitled = sale_invoice_vector_doc();
        untitled
            .rows
            .retain(|row| !matches!(row, SaleInvoiceRow::Title { .. }));
        assert!(normalize_sale_invoice_doc(&untitled).is_err());
        let mut long = sale_invoice_vector_doc();
        long.rows.push(SaleInvoiceRow::Text {
            text: "x".repeat(241),
            bold: false,
        });
        assert!(normalize_sale_invoice_doc(&long).is_err());
        let mut control = sale_invoice_vector_doc();
        control.rows.push(SaleInvoiceRow::Text {
            text: "a\u{1b}@b".into(),
            bold: false,
        });
        assert_eq!(
            normalize_sale_invoice_doc(&control).unwrap().rows.last(),
            Some(&SaleInvoiceRow::Text {
                text: "a @b".into(),
                bold: false
            }),
            "a printer command in a customer field prints as text"
        );
        assert!(serde_json::from_value::<SaleInvoiceDoc>(serde_json::json!({
            "invoiceId": "x", "invoiceNumber": "1", "rows": [{"kind": "title", "text": "T"}], "storeVatNumber": "x"
        }))
        .is_err());
    }

    fn safe_repair_intake_doc() -> RepairIntakeDoc {
        RepairIntakeDoc {
            projection_source: "repair_authorized_projection_v1".into(),
            projection_version: 7,
            projected_at: "2026-08-25T09:10:12Z".into(),
            repair_id: "11111111-1111-4111-8111-111111111111".into(),
            repair_number: "R-ATH-26-000001".into(),
            customer_display_name: Some("Alex P.".into()),
            safe_device_label: "Apple iPhone 15 - Black".into(),
            masked_identifier: Some("IMEI **** 1234".into()),
            received_at: "2026-08-25T09:10:11Z".into(),
            due_at: Some("2026-08-27T12:00:00Z".into()),
            branch_name: "Athens Central".into(),
            branch_contact: Some("+30 210 000 0000".into()),
        }
    }

    fn safe_repair_label_doc() -> RepairLabelDoc {
        RepairLabelDoc {
            projection_source: "repair_authorized_projection_v1".into(),
            projection_version: 7,
            projected_at: "2026-08-25T09:10:12Z".into(),
            repair_id: "11111111-1111-4111-8111-111111111111".into(),
            repair_number: "R-ATH-26-000001".into(),
            safe_device_label: "Apple iPhone 15 - Black".into(),
            masked_identifier: Some("IMEI **** 1234".into()),
            ..RepairLabelDoc::default()
        }
    }

    /// The words on the repair intake slip and label, as `receipt_label` keys
    /// (THE-439). English prints the key itself.
    const REPAIR_PRINT_KEYS: [&str; 10] = [
        "NOT A FISCAL RECEIPT",
        "REPAIR INTAKE",
        "Repair",
        "Customer",
        "Device",
        "Identifier",
        "Received on",
        "Due",
        "Branch",
        "Contact",
    ];

    /// The bytes a Greek-code-page printer receives for this text.
    fn cp737(text: &str) -> Vec<u8> {
        let mut builder = EscPosBuilder::new().with_greek();
        builder.text(text);
        builder.build()
    }

    fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
        count_sequence(haystack, needle) > 0
    }

    /// A terminal in `language`, on the Greek code page a non-English terminal
    /// auto-selects for a default profile.
    fn repair_print_cfg(language: &str, paper_width: PaperWidth) -> LayoutConfig {
        LayoutConfig {
            paper_width,
            language: language.into(),
            character_set: "PC737_GREEK".into(),
            show_logo: false,
            ..LayoutConfig::default()
        }
    }

    #[test]
    fn repair_intake_and_label_are_deterministic_non_fiscal_58_and_80mm() {
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
            let cfg = LayoutConfig {
                footer_text: Some("VAT 123 / receipt 999 / diagnosis secret".into()),
                ..repair_print_cfg("el", paper_width)
            };
            let intake = ReceiptDocument::RepairIntake(safe_repair_intake_doc());
            let label = ReceiptDocument::RepairLabel(RepairLabelDoc {
                projection_source: "repair_authorized_projection_v1".into(),
                projection_version: 7,
                projected_at: "2026-08-25T09:10:12Z".into(),
                repair_id: "11111111-1111-4111-8111-111111111111".into(),
                repair_number: "R-ATH-26-000001".into(),
                safe_device_label: "Apple iPhone 15 - Black".into(),
                masked_identifier: Some("IMEI **** 1234".into()),
                ..RepairLabelDoc::default()
            });
            let first = render_escpos(&intake, &cfg).bytes;
            assert_eq!(first, render_escpos(&intake, &cfg).bytes);
            let intake_text = String::from_utf8_lossy(&first);
            // THE-439: the notice is in the terminal language only.
            assert!(contains_bytes(
                &first,
                &cp737("ΔΕΝ ΑΠΟΤΕΛΕΙ ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ")
            ));
            assert!(!intake_text.contains("NON-FISCAL"));
            assert!(intake_text.contains("R-ATH-26-000001"));
            assert!(intake_text.contains("repair:11111111-1111-4111-8111-111111111111"));
            for forbidden in [
                "receipt 999",
                "diagnosis secret",
                "amount due",
                "PIN",
                "CVV",
            ] {
                assert!(!intake_text.contains(forbidden));
            }
            let label_bytes = render_escpos(&label, &cfg).bytes;
            assert_eq!(label_bytes, render_escpos(&label, &cfg).bytes);
            assert!(contains_bytes(
                &label_bytes,
                &cp737("ΔΕΝ ΑΠΟΤΕΛΕΙ ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ")
            ));
            assert!(!String::from_utf8_lossy(&label_bytes).contains("NON-FISCAL"));

            let html = render_html(&intake, &cfg);
            assert!(html.contains(
                "<div class=\"status-banner canceled\">ΔΕΝ ΑΠΟΤΕΛΕΙ ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ</div>"
            ));
            assert!(!html.contains("NON-FISCAL"));
            assert!(!html.contains("diagnosis secret"));
            assert!(html
                .contains("data-repair-barcode=\"repair:11111111-1111-4111-8111-111111111111\""));

            let (raster, _) = render_classic_raster_exact_preview_data_url(&intake, &cfg)
                .expect("repair raster preview");
            assert!(raster.starts_with("data:image/png;base64,"));
            assert!(
                repair_code39_pattern("11111111-1111-4111-8111-111111111111")
                    .expect("valid repair barcode")
                    .len()
                    > 100
            );
        }
    }

    #[test]
    fn repair_print_words_translate_in_every_language() {
        for key in REPAIR_PRINT_KEYS {
            assert_eq!(receipt_label("en", key), key);
        }
        for lang in ["el", "de", "fr", "it", "sq"] {
            for key in REPAIR_PRINT_KEYS {
                let translated = receipt_label(lang, key);
                assert!(!translated.trim().is_empty(), "{lang}: {key} is empty");
                if (lang, key) == ("fr", "Contact") {
                    // The same word in French.
                    assert_eq!(translated, "Contact");
                } else {
                    assert_ne!(translated, key, "{lang}: {key} falls back to English");
                }
            }
            // Printed in capitals; Greek capitals carry no tonos.
            for key in ["NOT A FISCAL RECEIPT", "REPAIR INTAKE"] {
                let text = receipt_label(lang, key);
                assert_eq!(
                    text,
                    text.to_uppercase(),
                    "{lang}: {key} is not in capitals"
                );
                assert!(
                    !text.chars().any(|ch| "ΆΈΉΊΌΎΏΐΰ".contains(ch)),
                    "{lang}: {key} carries a tonos"
                );
            }
        }
    }

    #[test]
    fn repair_intake_and_label_print_greek_and_albanian_only() {
        let intake = ReceiptDocument::RepairIntake(safe_repair_intake_doc());
        let label = ReceiptDocument::RepairLabel(safe_repair_label_doc());
        let old_english = [
            "NON-FISCAL",
            "REPAIR INTAKE",
            "Repair",
            "Customer",
            "Device",
            "Identifier",
            "Received",
            "Due",
            "Branch",
            "Contact",
        ];
        let old_greek = [
            "ΔΕΝ ΑΠΟΤΕΛΕΙ",
            "ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ",
            "ΠΑΡΑΛΑΒΗ",
            "Επισκευή",
            "Πελάτης",
            "Συσκευή",
            "Παραλαβή",
            "Προθεσμία",
            "Κατάστημα",
            "Επικοινωνία",
        ];
        let greek = [
            "ΔΕΝ ΑΠΟΤΕΛΕΙ ΦΟΡΟΛΟΓΙΚΗ ΑΠΟΔΕΙΞΗ",
            "ΠΑΡΑΛΑΒΗ ΕΠΙΣΚΕΥΗΣ",
            "Επισκευή",
            "Πελάτης",
            "Συσκευή",
            "Αναγνωριστικό",
            "Παραλαβή",
            "Προθεσμία",
            "Κατάστημα",
            "Επικοινωνία",
        ];
        let albanian = [
            "NUK ËSHTË KUPON FISKAL",
            "PRANIM PËR RIPARIM",
            "Riparimi",
            "Klienti",
            "Pajisja",
            "Identifikuesi",
            "Pranuar më",
            "Afati",
            "Dega",
            "Kontakti",
        ];

        for (lang, expected) in [("el", greek), ("sq", albanian)] {
            for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
                let cfg = repair_print_cfg(lang, paper_width);
                let intake_bytes = render_escpos(&intake, &cfg).bytes;
                let label_bytes = render_escpos(&label, &cfg).bytes;
                let intake_html = render_html(&intake, &cfg);
                let label_html = render_html(&label, &cfg);

                let [notice, title, labels @ ..] = expected;
                for text in [notice, title] {
                    assert!(
                        contains_bytes(&intake_bytes, &cp737(text)),
                        "{lang}: ESC/POS intake lacks {text}"
                    );
                    assert!(
                        intake_html.contains(text),
                        "{lang}: HTML intake lacks {text}"
                    );
                }
                for text in labels {
                    assert!(
                        contains_bytes(&intake_bytes, &cp737(text)),
                        "{lang}: ESC/POS intake lacks {text}"
                    );
                    assert!(
                        intake_html.contains(&format!("<span class=\"k\">{text}</span>")),
                        "{lang}: HTML intake lacks {text}"
                    );
                }
                assert!(contains_bytes(&label_bytes, &cp737(notice)));
                assert!(label_html.contains(notice));

                for old in old_english {
                    for (kind, bytes) in [("intake", &intake_bytes), ("label", &label_bytes)] {
                        assert!(
                            !contains_bytes(bytes, old.as_bytes()),
                            "{lang}: ESC/POS {kind} still prints {old}"
                        );
                    }
                    assert!(
                        !intake_html.contains(&format!("<span class=\"k\">{old}</span>")),
                        "{lang}: HTML intake still labels {old}"
                    );
                }
                for html in [&intake_html, &label_html] {
                    assert!(!html.contains("NON-FISCAL") && !html.contains("REPAIR INTAKE"));
                }
                if lang == "sq" {
                    for old in old_greek {
                        for (kind, bytes) in [("intake", &intake_bytes), ("label", &label_bytes)] {
                            assert!(
                                !contains_bytes(bytes, &cp737(old)),
                                "sq: ESC/POS {kind} still prints {old}"
                            );
                        }
                        assert!(!intake_html.contains(old) && !label_html.contains(old));
                    }
                }
            }
        }
    }

    #[test]
    fn repair_data_prints_the_same_bytes_in_every_language() {
        let intake = ReceiptDocument::RepairIntake(safe_repair_intake_doc());
        let label = ReceiptDocument::RepairLabel(safe_repair_label_doc());
        let reverse_off = [0x1d, 0x42, 0x00];
        // Everything the label prints after its notice is repair data.
        let label_data = |bytes: &[u8]| {
            let end = bytes
                .windows(reverse_off.len())
                .position(|window| window == reverse_off)
                .expect("the notice closes its reverse block");
            bytes[end + reverse_off.len()..].to_vec()
        };
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
            let english_label =
                label_data(&render_escpos(&label, &repair_print_cfg("en", paper_width)).bytes);
            assert!(contains_bytes(&english_label, b"R-ATH-26-000001"));
            assert!(contains_bytes(&english_label, b"IMEI **** 1234"));
            for lang in ["en", "el", "de", "fr", "it", "sq"] {
                let cfg = repair_print_cfg(lang, paper_width);
                let intake_bytes = render_escpos(&intake, &cfg).bytes;
                for value in [
                    "R-ATH-26-000001",
                    "Alex P.",
                    "Apple iPhone 15 - Black",
                    "IMEI **** 1234",
                    "Athens Central",
                    "+30 210 000 0000",
                    "repair:11111111-1111-4111-8111-111111111111",
                ] {
                    assert!(
                        contains_bytes(&intake_bytes, value.as_bytes()),
                        "{lang}: intake changed {value}"
                    );
                }
                assert_eq!(
                    label_data(&render_escpos(&label, &cfg).bytes),
                    english_label,
                    "{lang}: label data differs from English"
                );
                for html in [render_html(&intake, &cfg), render_html(&label, &cfg)] {
                    assert!(html.contains(
                        "data-repair-barcode=\"repair:11111111-1111-4111-8111-111111111111\""
                    ));
                    assert!(html.contains("R-ATH-26-000001"));
                }
            }
        }
    }

    /// Repair documents print raster only on the classic template, whose text
    /// grows with the user's text scale (0.8–2.0, default 1.25).
    fn repair_raster_cfg(language: &str, paper_width: PaperWidth, text_scale: f32) -> LayoutConfig {
        LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            text_scale,
            ..repair_print_cfg(language, paper_width)
        }
    }

    #[test]
    fn repair_notice_stays_inside_the_raster_banner_in_every_language() {
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
            for text_scale in [0.8, 1.25, 2.0] {
                for lang in ["en", "el", "de", "fr", "it", "sq"] {
                    let cfg = repair_raster_cfg(lang, paper_width, text_scale);
                    let composer = TtfReceiptComposer::try_new(&cfg).expect("raster fonts");
                    let notice = receipt_label(lang, "NOT A FISCAL RECEIPT");
                    let lines = composer.reverse_banner_lines(notice);
                    assert_eq!(lines.join(" "), notice, "{lang}: the banner lost words");
                    for line in &lines {
                        let width = composer.text_width(line, composer.preset.banner_style);
                        assert!(
                            width <= composer.content_width,
                            "{lang}: «{line}» is {width} dots on a {} dot banner",
                            composer.content_width
                        );
                    }
                }
            }
        }
        // At the default scale the whole Greek notice is wider than a 58 mm and
        // an 80 mm roll: on one banner line it would run off the paper.
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
            let cfg = repair_raster_cfg("el", paper_width, 1.25);
            let composer = TtfReceiptComposer::try_new(&cfg).expect("raster fonts");
            let notice = receipt_label("el", "NOT A FISCAL RECEIPT");
            assert!(
                composer.text_width(notice, composer.preset.banner_style) > composer.content_width
            );
            assert_eq!(composer.reverse_banner_lines(notice).len(), 2);
        }

        // Both documents really take the raster path, in Greek and in Albanian.
        let intake = ReceiptDocument::RepairIntake(safe_repair_intake_doc());
        let label = ReceiptDocument::RepairLabel(safe_repair_label_doc());
        for lang in ["el", "sq"] {
            let cfg = repair_raster_cfg(lang, PaperWidth::Mm58, 1.25);
            for document in [&intake, &label] {
                // A failed raster render falls back to text mode.
                assert_eq!(
                    render_escpos(document, &cfg).body_mode,
                    EscPosBodyMode::RasterExact,
                    "{lang}"
                );
            }
            let (raster, _) = render_classic_raster_exact_preview_data_url(&intake, &cfg)
                .expect("repair raster preview");
            assert!(raster.starts_with("data:image/png;base64,"));
        }
    }

    #[test]
    fn a_fitting_reverse_banner_is_not_wrapped() {
        let cfg = repair_print_cfg("en", PaperWidth::Mm80);
        let mut wrapped = TtfReceiptComposer::try_new(&cfg).expect("raster fonts");
        let mut plain = TtfReceiptComposer::try_new(&cfg).expect("raster fonts");
        wrapped.draw_wrapped_reverse_banner("NOT A FISCAL RECEIPT");
        plain.draw_reverse_banner("NOT A FISCAL RECEIPT");
        assert_eq!(wrapped.y, plain.y);
        assert_eq!(wrapped.image.as_raw(), plain.image.as_raw());
    }

    #[test]
    fn repair_print_contract_rejects_unknown_sensitive_fields() {
        let value = serde_json::json!({
            "repair_id": "11111111-1111-4111-8111-111111111111",
            "repair_number": "R-ATH-26-000001",
            "safe_device_label": "Phone",
            "received_at": "2026-08-25T09:10:11Z",
            "branch_name": "Athens",
            "diagnosis": "private"
        });
        assert!(serde_json::from_value::<RepairIntakeDoc>(value).is_err());
    }

    #[test]
    fn repair_print_projection_rejects_forged_or_unmasked_values_and_strips_controls() {
        for mutate in [
            ("repair_id", "not-a-uuid"),
            ("received_at", "not-a-time"),
            ("masked_identifier", "356938035643809"),
            ("safe_device_label", "PIN 1234"),
            ("branch_contact", "password"),
            ("safe_device_label", "CVV"),
            ("projection_source", "client_supplied"),
        ] {
            let mut value = serde_json::to_value(safe_repair_intake_doc()).unwrap();
            value[mutate.0] = serde_json::Value::String(mutate.1.into());
            let doc: RepairIntakeDoc = serde_json::from_value(value).unwrap();
            assert!(
                normalize_repair_intake_doc(&doc).is_err(),
                "accepted hostile {}",
                mutate.0
            );
        }

        let mut controlled = safe_repair_intake_doc();
        controlled.customer_display_name = Some("Alex\u{1b}@P.\u{0}".into());
        controlled.safe_device_label = "Apple\u{1d}VPhone".into();
        let normalized = normalize_repair_intake_doc(&controlled).expect("sanitized projection");
        assert_eq!(
            normalized.customer_display_name.as_deref(),
            Some("Alex @P.")
        );
        assert_eq!(normalized.safe_device_label, "Apple VPhone");
        let bytes = render_escpos(
            &ReceiptDocument::RepairIntake(normalized),
            &LayoutConfig::default(),
        )
        .bytes;
        // The encoder emits one initialize and one cut command. Sanitized field
        // data must not inject additional control sequences.
        assert_eq!(count_sequence(&bytes, &[0x1b, b'@']), 1);
        assert_eq!(count_sequence(&bytes, &[0x1d, b'V']), 1);
    }

    fn count_sequence(bytes: &[u8], seq: &[u8]) -> usize {
        if seq.is_empty() {
            return 0;
        }
        bytes
            .windows(seq.len())
            .filter(|window| *window == seq)
            .count()
    }

    fn count_text(text: &str, needle: &str) -> usize {
        text.match_indices(needle).count()
    }

    #[test]
    fn wrapping_hard_breaks_a_single_token_that_exceeds_the_print_width() {
        let lines = wrap("KONSTANTINOYPOLEOS THEOFYLAKTOS", 12);

        assert!(lines.len() > 2);
        assert!(
            lines.iter().all(|line| line.chars().count() <= 12),
            "every wrapped line must fit the configured character width: {lines:?}"
        );
    }

    #[test]
    fn raster_pair_wraps_a_long_customer_name_below_its_label() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "el".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let long_name = "ΚΩΝΣΤΑΝΤΙΝΟΥΠΟΛΕΩΣ ΘΕΟΦΥΛΑΚΤΟΣ ΠΑΠΑΔΟΠΟΥΛΟΣ";
        let mut composer = TtfReceiptComposer::try_new(&cfg).expect("load receipt fonts");
        let style = composer.preset.contact_style;
        let start_y = composer.y;
        let label = receipt_label("el", "Customer");
        let expected_value_lines = wrap_pixels(long_name, composer.content_width, |line| {
            composer.text_width(line, style)
        });

        assert!(
            expected_value_lines.len() >= 2,
            "fixture must require multiple printed value lines"
        );

        composer.draw_pair(label, long_name, style);
        let rendered_lines = (composer.y - start_y) / style.line_height;

        assert!(
            rendered_lines > expected_value_lines.len() as i32,
            "long pair value must render below the label on all required lines"
        );
    }

    /// What a driver's deliveries brought in, as `(method, orders, cents)`.
    fn driver_collections(deliveries: i64, tenders: &[(&str, i64, i64)]) -> DriverCollections {
        let mut collections = DriverCollections::default();
        collections.deliveries = deliveries;
        for (tender, orders, cents) in tenders {
            collections.add(tender, *orders, *cents, 0);
        }
        collections
    }

    fn driver_slip_rows(doc: &ShiftCheckoutDoc) -> Vec<DriverCheckoutRow> {
        driver_checkout_rows(&shift_checkout_driver_figures(doc))
    }

    fn sample_driver_shift_checkout_doc() -> ShiftCheckoutDoc {
        let mut collections = driver_collections(4, &[("card", 1, 1250), ("cash", 3, 1800)]);
        collections.add_cancelled(1, 550);
        ShiftCheckoutDoc {
            shift_id: "SHIFT-DRIVER-001".to_string(),
            role_type: "driver".to_string(),
            staff_name: "Driver One".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 4,
            sales_amount: 42.5,
            total_expenses: 3.0,
            cash_refunds: 0.0,
            opening_amount: 25.0,
            expected_amount: Some(40.0),
            closing_amount: Some(38.0),
            variance_amount: Some(-2.0),
            driver_collections: collections,
            total_tips: 2.0,
            amount_to_return: 40.0,
            ..ShiftCheckoutDoc::default()
        }
    }

    #[test]
    fn format_datetime_human_converts_stored_timestamps_to_the_store_time() {
        let iso = "2026-03-05T23:30:00Z";
        assert_eq!(
            format_datetime_human(iso, Some(chrono_tz::Europe::Athens)),
            "06/03/2026 01:30"
        );
        assert_eq!(
            format_datetime_human(iso, Some(chrono_tz::America::New_York)),
            "05/03/2026 18:30"
        );
        // SQLite's offset-less `datetime('now')` text is UTC, not wall time.
        assert_eq!(
            format_datetime_human("2026-03-05 23:30:00", Some(chrono_tz::Europe::Zurich)),
            "06/03/2026 00:30"
        );
        assert_eq!(
            format_datetime_human("not a time", Some(chrono_tz::Europe::Zurich)),
            "not a time"
        );

        // Without a store zone the device's clock is used, as before.
        let expected_device = chrono::DateTime::parse_from_rfc3339(iso)
            .expect("parse rfc3339")
            .with_timezone(&chrono::Local)
            .format("%d/%m/%Y %H:%M")
            .to_string();
        assert_eq!(format_datetime_human(iso, None), expected_device);
    }

    #[test]
    fn renders_qr_when_enabled() {
        let cfg = LayoutConfig {
            show_qr_code: true,
            qr_data: Some("https://example.com".to_string()),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            report_date: "2026-02-24".to_string(),
            generated_at: "2026-02-24T10:00:00Z".to_string(),
            ..ZReportDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert!(out.bytes.windows(3).any(|w| w == [0x1D, b'(', b'k']));
    }

    #[test]
    fn greek_bitmap_warns() {
        let cfg = LayoutConfig {
            character_set: "PC737_GREEK".to_string(),
            greek_render_mode: Some("bitmap".to_string()),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-1".to_string(),
            order_type: "dine-in".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert!(out
            .warnings
            .iter()
            .any(|w| w.code == "greek_bitmap_fallback"));
    }

    #[test]
    fn text_render_uses_star_commands_when_star_line_emulation_is_forced() {
        let cfg = LayoutConfig {
            character_set: "PC737_GREEK".to_string(),
            emulation_mode: ReceiptEmulationMode::StarLine,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-2".to_string(),
            order_type: "dine-in".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);

        assert!(out.bytes.windows(4).any(|w| w == [0x1B, 0x1D, 0x74, 15]));
        assert!(out.bytes.windows(3).any(|w| w == [0x1B, 0x64, 0x01]));
        assert!(!out.bytes.windows(4).any(|w| w == [0x1D, 0x56, 0x41, 0x10]));
    }

    #[test]
    fn modern_template_emits_more_large_text_commands_than_classic() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-12".to_string(),
            order_type: "dine-in".to_string(),
            created_at: "2026-02-24".to_string(),
            items: vec![ReceiptItem {
                name: "Club Sandwich".to_string(),
                quantity: 1.0,
                total: 8.5,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 8.5,
                emphasize: true,
                discount_percent: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let classic = LayoutConfig {
            template: ReceiptTemplate::Classic,
            ..LayoutConfig::default()
        };
        let modern = LayoutConfig {
            template: ReceiptTemplate::Modern,
            ..LayoutConfig::default()
        };

        let classic_render = render_escpos(&doc, &classic);
        let modern_render = render_escpos(&doc, &modern);
        let classic_large = count_sequence(&classic_render.bytes, &[0x1D, 0x21, 0x01]);
        let modern_large = count_sequence(&modern_render.bytes, &[0x1D, 0x21, 0x01]);
        assert!(modern_large > classic_large);
    }

    #[test]
    fn efood_receipt_preview_marks_removed_material_in_greek() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "EFOOD-5847".to_string(),
            order_type: "pickup".to_string(),
            items: vec![ReceiptItem {
                name: "Club sandwich λαχανικών".to_string(),
                quantity: 1.0,
                total: 6.7,
                customizations: vec![ReceiptCustomizationLine {
                    name: "Ντομάτα".to_string(),
                    quantity: 1.0,
                    is_without: true,
                    ..ReceiptCustomizationLine::default()
                }],
                ..ReceiptItem::default()
            }],
            platform_slip: Some(PlatformSlipInfo {
                plugin: "efood".to_string(),
                short_code: Some("5847".to_string()),
                ..PlatformSlipInfo::default()
            }),
            ..OrderReceiptDoc::default()
        });
        let cfg = LayoutConfig {
            language: "el".to_string(),
            ..LayoutConfig::default()
        };
        let html = render_html(&doc, &cfg);
        assert!(html.contains("Χωρίς"));
        assert!(html.contains("Ντομάτα"));
    }

    #[test]
    fn renders_customizations_with_plus_and_without_sections() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-99".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-02-24".to_string(),
            items: vec![ReceiptItem {
                name: "Pizza".to_string(),
                quantity: 1.0,
                total: 10.0,
                customizations: vec![
                    ReceiptCustomizationLine {
                        name: "Mushrooms".to_string(),
                        quantity: 2.0,
                        is_without: false,
                        is_little: false,
                        price: Some(0.5),
                    },
                    ReceiptCustomizationLine {
                        name: "Onions".to_string(),
                        quantity: 1.0,
                        is_without: true,
                        is_little: false,
                        price: None,
                    },
                ],
                ..ReceiptItem::default()
            }],
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &LayoutConfig::default());
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(
            !text.contains("+ Ingredients"),
            "should not print 'Ingredients' header"
        );
        assert!(text.contains("- Without"));
        assert!(text.contains("Mushrooms"));
        assert!(text.contains("Onions"));
        let mushroom_pos = text.find("Mushrooms").unwrap_or(usize::MAX);
        let without_pos = text.find("- Without").unwrap_or(usize::MAX);
        assert!(mushroom_pos < without_pos);
    }

    #[test]
    fn delivery_block_renders_for_completed_delivery_with_driver() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-77".to_string(),
            order_type: "delivery".to_string(),
            status: "completed".to_string(),
            created_at: "2026-02-24".to_string(),
            customer_phone: Some("6900000000".to_string()),
            delivery_address: Some("Main St 12".to_string()),
            delivery_city: Some("Athens".to_string()),
            delivery_postal_code: Some("10558".to_string()),
            delivery_floor: Some("3".to_string()),
            name_on_ringer: Some("Papadopoulos".to_string()),
            driver_name: Some("Nikos Driver".to_string()),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &LayoutConfig::default());
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("DELIVERY"));
        assert!(text.contains("Driver"));
        assert!(text.contains("Nikos Driver"));
        assert!(text.contains("Main St 12"));
        assert!(text.contains("Athens"));
        assert!(text.contains("10558"));
        assert!(text.contains("Papadopoulos"));
        assert!(text.contains("6900000000"));
        let delivery_pos = text.find("DELIVERY").unwrap_or(usize::MAX);
        let phone_pos = text.find("Phone").unwrap_or(usize::MAX);
        assert!(delivery_pos < phone_pos);
    }

    #[test]
    fn delivery_block_renders_for_delivery_orders_even_before_final_status() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-78".to_string(),
            order_type: "delivery".to_string(),
            status: "preparing".to_string(),
            created_at: "2026-02-24".to_string(),
            driver_name: Some("Nikos Driver".to_string()),
            delivery_address: Some("Main St 12".to_string()),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &LayoutConfig::default());
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("Driver"));
        assert!(text.contains("Nikos Driver"));
        assert!(text.contains("Main St 12"));
    }

    #[test]
    fn delivery_block_renders_address_when_driver_name_missing() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-79".to_string(),
            order_type: "delivery".to_string(),
            status: "delivered".to_string(),
            created_at: "2026-02-24".to_string(),
            delivery_address: Some("Main St 12".to_string()),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &LayoutConfig::default());
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(!text.contains("Driver"));
        assert!(text.contains("Main St 12"));
    }

    #[test]
    fn order_receipt_renders_customer_phone_when_present() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-80".to_string(),
            order_type: "dine-in".to_string(),
            status: "completed".to_string(),
            created_at: "2026-02-24".to_string(),
            customer_name: Some("John Doe".to_string()),
            customer_phone: Some("+30 6900000000".to_string()),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &LayoutConfig::default());
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("Phone"));
        assert!(text.contains("+30 6900000000"));
    }

    #[test]
    fn classic_receipt_header_includes_branch_then_left_address_phone_vat_sequence() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            organization_name: "Brand Co".to_string(),
            store_subtitle: Some("Downtown Branch".to_string()),
            store_address: Some("Main St 10".to_string()),
            store_phone: Some("2100000000".to_string()),
            vat_number: Some("123456789".to_string()),
            tax_office: Some("DOY ATHENS".to_string()),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-81".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        let branch_pos = text.find("Downtown Branch").unwrap_or(usize::MAX);
        let address_pos = text.find("Main St 10").unwrap_or(usize::MAX);
        let phone_pos = text.find("2100000000").unwrap_or(usize::MAX);
        let vat_pos = text.find("VAT: 123456789").unwrap_or(usize::MAX);

        assert!(branch_pos < address_pos);
        assert!(address_pos < phone_pos);
        assert!(phone_pos < vat_pos);
        assert!(text.contains("Downtown Branch"));
        assert!(text.contains("Phone: 2100000000"));
        assert!(text.contains("VAT: 123456789"));
        assert!(text.contains("TAX_OFFICE: DOY ATHENS"));
        assert!(!text.contains("Brand Co"));

        // Modern template skips store name in HEADER (it appears in footer)
        let modern_cfg = LayoutConfig {
            template: ReceiptTemplate::Modern,
            organization_name: "Brand Co".to_string(),
            store_subtitle: Some("Downtown Branch".to_string()),
            store_address: Some("Main St 10".to_string()),
            ..LayoutConfig::default()
        };
        let modern_out = render_escpos(&doc, &modern_cfg);
        let modern_text = String::from_utf8_lossy(&modern_out.bytes);
        // Store name should NOT appear before the address (i.e. not in header)
        let addr_pos = modern_text.find("Main St 10").unwrap();
        assert!(!modern_text[..addr_pos].contains("Brand Co"));
        assert!(!modern_text[..addr_pos].contains("Downtown Branch"));
    }

    #[test]
    fn classic_receipt_header_has_three_rules_when_address_present() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            store_address: Some("Main St 10".to_string()),
            store_phone: Some("2100000000".to_string()),
            vat_number: Some("123456789".to_string()),
            tax_office: Some("DOY ATHENS".to_string()),
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-81A".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        let rule_str = "-".repeat(cfg.paper_width.chars() / 2);
        let rules = count_text(&text, &rule_str);
        assert!(rules >= 3, "expected at least 3 rules, got {rules}");
    }

    #[test]
    fn classic_receipt_header_splits_address_by_comma_newline_and_pipe() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            store_address: Some(
                "KONSTANTINOUPOLEOS 62\nTHESSALONIKI | CENTER, TK 54622".to_string(),
            ),
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "ORD-20260303-00019".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("KONSTANTINOUPOLEOS 62"));
        assert!(text.contains("THESSALONIKI"));
        assert!(text.contains("CENTER"));
        assert!(text.contains("TK 54622"));
        assert!(!text.contains("THESSALONIKI | CENTER"));
    }

    #[test]
    fn classic_receipt_has_no_extra_rule_or_gap_before_order_banner() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            store_address: Some("Main St 10, Thessaloniki".to_string()),
            store_phone: Some("2100000000".to_string()),
            vat_number: Some("123456789".to_string()),
            tax_office: Some("DOY ATHENS".to_string()),
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "ORD-20260303-00019".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        let banner_pos = text.find("#00019").unwrap_or(usize::MAX);
        assert!(banner_pos != usize::MAX, "banner text not found");

        let prefix = &text[..banner_pos];
        let rule = "-".repeat(cfg.paper_width.chars() / 2);
        assert_eq!(
            count_text(prefix, &rule),
            3,
            "expected only header rules before banner"
        );

        let last_rule_pos = prefix.rfind(&rule).unwrap_or(usize::MAX);
        assert!(last_rule_pos != usize::MAX, "last header rule not found");
        let between = &prefix[last_rule_pos + rule.len()..];
        let lf_count = between.as_bytes().iter().filter(|&&b| b == b'\n').count();
        assert_eq!(
            lf_count, 1,
            "unexpected blank line between header and banner"
        );
    }

    #[test]
    fn classic_receipt_has_single_rule_between_subtotal_and_total() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-81B".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            totals: vec![
                TotalsLine {
                    label: "Subtotal".to_string(),
                    amount: 9.2,
                    emphasize: false,
                    discount_percent: None,
                },
                TotalsLine {
                    label: "TOTAL".to_string(),
                    amount: 9.2,
                    emphasize: true,
                    discount_percent: None,
                },
            ],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        let subtotal_pos = text.find("Subtotal:").unwrap_or(usize::MAX);
        let total_pos = text.find("TOTAL:").unwrap_or(usize::MAX);
        assert!(subtotal_pos < total_pos);
        let between = &text[subtotal_pos..total_pos];
        assert!(!between.contains("\n\n\n"), "unexpected extra gap");
        let rule_str = "-".repeat(cfg.paper_width.chars() / 2);
        let between_rules = between.matches(&rule_str).count();
        assert_eq!(between_rules, 1, "expected single rule before TOTAL");
    }

    #[test]
    fn classic_receipt_footer_prints_separator_above_and_below() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            footer_text: Some("Thank you".to_string()),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-81C".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        let eff_width = cfg.paper_width.chars() / 2;
        let short_star = "*".repeat(14);
        let long_star = "*".repeat(eff_width);
        let short_line = format!("{short_star}\n");
        let long_line = format!("{long_star}\n");
        let short_pos = text.find(&short_line).unwrap_or(usize::MAX);
        let long_pos = text.rfind(&long_line).unwrap_or(usize::MAX);
        assert!(short_pos != usize::MAX, "short top star line missing");
        assert!(long_pos != usize::MAX, "long bottom star line missing");
        assert!(
            short_pos < long_pos,
            "expected top short stars before bottom long stars"
        );
        let top_rule = "-".repeat(eff_width);
        let top_rule_pos = text.find(&top_rule).unwrap_or(usize::MAX);
        assert!(
            top_rule_pos < short_pos,
            "expected dashed separator before footer stars"
        );
    }

    #[test]
    fn classic_receipt_honors_requested_font_type_for_customer_receipts() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            font_type: FontType::B,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "ORD-FONT-00019".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert!(count_sequence(&out.bytes, &[0x1B, 0x4D, 0x01]) >= 1);
    }

    #[test]
    fn classic_receipt_spacious_density_emits_more_blank_line_groups_than_compact() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-92D".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 9.2,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let compact = LayoutConfig {
            template: ReceiptTemplate::Classic,
            command_profile: CommandProfile::SafeText,
            layout_density: LayoutDensity::Compact,
            ..LayoutConfig::default()
        };
        let spacious = LayoutConfig {
            template: ReceiptTemplate::Classic,
            command_profile: CommandProfile::SafeText,
            layout_density: LayoutDensity::Spacious,
            ..LayoutConfig::default()
        };

        let compact_text =
            String::from_utf8_lossy(&render_escpos(&doc, &compact).bytes).to_string();
        let spacious_text =
            String::from_utf8_lossy(&render_escpos(&doc, &spacious).bytes).to_string();

        assert!(count_text(&compact_text, "\n\n") <= count_text(&spacious_text, "\n\n"));
    }

    #[test]
    fn classic_receipt_normal_header_emphasis_reduces_bold_section_headers() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-92E".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 9.2,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let strong = LayoutConfig {
            template: ReceiptTemplate::Classic,
            header_emphasis: HeaderEmphasis::Strong,
            ..LayoutConfig::default()
        };
        let normal = LayoutConfig {
            template: ReceiptTemplate::Classic,
            header_emphasis: HeaderEmphasis::Normal,
            ..LayoutConfig::default()
        };

        let strong_out = render_escpos(&doc, &strong);
        let normal_out = render_escpos(&doc, &normal);

        assert!(
            count_sequence(&strong_out.bytes, &[0x1B, 0x45, 0x01])
                > count_sequence(&normal_out.bytes, &[0x1B, 0x45, 0x01])
        );
    }

    #[test]
    fn printed_currency_suffix_formats_codes_without_changing_iso_data() {
        for code in ["EUR", "eur", " EuR "] {
            assert_eq!(printed_currency_suffix(code), " \u{20AC}");
        }
        assert_eq!(printed_currency_suffix(" chf "), " CHF");
        assert_eq!(printed_currency_suffix("USD"), " USD");
        for code in ["", "EU", "EURO", "12A", "?"] {
            assert_eq!(printed_currency_suffix(code), " ?");
        }
    }

    fn euro_order_document() -> ReceiptDocument {
        ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            currency: Some("EUR".into()),
            order_number: "1".into(),
            totals: vec![TotalsLine {
                label: "TOTAL".into(),
                amount: 1.2,
                emphasize: true,
                discount_percent: None,
            }],
            ..OrderReceiptDoc::default()
        })
    }

    #[test]
    fn customer_slip_notice_precedes_closing_even_with_store_qr() {
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
            for doc in [
                euro_order_document(),
                ReceiptDocument::DeliverySlip(OrderReceiptDoc::default()),
            ] {
                let cfg = LayoutConfig {
                    paper_width,
                    language: "en".into(),
                    template: ReceiptTemplate::Classic,
                    footer_text: Some("Bye".into()),
                    show_qr_code: true,
                    qr_data: Some("https://store.example".into()),
                    ..LayoutConfig::default()
                };
                let printed = |cfg: &LayoutConfig| {
                    escpos_text(&doc, cfg)
                        .replace("\x1ba\x01", "")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                };
                for text in [render_html(&doc, &cfg), printed(&cfg)] {
                    assert_eq!(text.matches("NOT A FISCAL RECEIPT").count(), 1, "{text}");
                    assert!(text.find("NOT A FISCAL RECEIPT").unwrap() < text.find("Bye").unwrap());
                }
                let bare = LayoutConfig {
                    footer_text: None,
                    ..cfg
                };
                assert!(printed(&bare).contains("NOT A FISCAL RECEIPT"));
            }
        }
    }

    #[test]
    fn euro_order_preview_and_supported_classic_text_use_euro() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            decimal_comma: true,
            detected_brand: crate::printers::PrinterBrand::Epson,
            escpos_code_page: Some(0),
            currency_symbol: " CHF".into(),
            ..LayoutConfig::default()
        };
        let document = euro_order_document();
        let preview_cfg = LayoutConfig {
            template: ReceiptTemplate::Modern,
            ..cfg.clone()
        };
        assert!(render_html(&document, &preview_cfg).contains("1.20 \u{20AC}"));
        assert!(escpos_text(&document, &cfg).contains("1,20 \u{20AC}"));
        let out = render_escpos(&document, &cfg);
        assert!(contains_bytes(
            &out.bytes,
            &[0x1B, 0x74, 19, 0xD5, 0x1B, 0x74, 0]
        ));
        assert!(!String::from_utf8_lossy(&out.bytes).contains("EUR"));
        if let ReceiptDocument::OrderReceipt(doc) = document {
            assert_eq!(doc.currency.as_deref(), Some("EUR"));
        }
    }

    #[test]
    fn classic_text_normalizes_frozen_currency_for_all_money_documents() {
        for currency in ["EUR", "CHF"] {
            let mut order = match euro_order_document() {
                ReceiptDocument::OrderReceipt(doc) => doc,
                _ => unreachable!(),
            };
            order.currency = Some(currency.into());
            let documents = [
                ReceiptDocument::OrderReceipt(order.clone()),
                ReceiptDocument::DeliverySlip(order),
                ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
                    currency: Some(currency.into()),
                    role_type: "cashier".into(),
                    opening_amount: 1.2,
                    gift_close: Some(sample_gift_close_line()),
                    ..ShiftCheckoutDoc::default()
                }),
                ReceiptDocument::ZReport(ZReportDoc {
                    currency: Some(currency.into()),
                    gross_sales: 1.2,
                    gift_close_lines: vec![sample_gift_close_line()],
                    ..ZReportDoc::default()
                }),
            ];
            for document in documents {
                for brand in [
                    crate::printers::PrinterBrand::Unknown,
                    crate::printers::PrinterBrand::Epson,
                ] {
                    let cfg = LayoutConfig {
                        template: ReceiptTemplate::Classic,
                        detected_brand: brand,
                        currency_symbol: printed_currency_suffix(currency),
                        ..LayoutConfig::default()
                    };
                    let out = render_escpos(&document, &cfg);
                    let text = escpos_text(&document, &cfg);
                    if currency == "CHF" {
                        assert!(text.contains(" CHF"), "{document:?}: {text}");
                    } else if brand == crate::printers::PrinterBrand::Unknown {
                        assert!(text.contains("EUR"), "{document:?}: {text}");
                    } else {
                        assert!(text.contains('\u{20AC}'), "{document:?}: {text}");
                    }
                    if brand == crate::printers::PrinterBrand::Unknown {
                        assert!(!out.bytes.contains(&0xD5), "unknown printer must use ASCII");
                    }
                }
                assert!(render_html(&document, &LayoutConfig::default())
                    .contains(if currency == "EUR" { "\u{20AC}" } else { "CHF" }));
            }
        }
    }

    #[test]
    fn classic_unsupported_code_page_and_platform_banner_fall_back_to_eur() {
        let mut order = match euro_order_document() {
            ReceiptDocument::OrderReceipt(doc) => doc,
            _ => unreachable!(),
        };
        order.status_label = Some("WOLT collect 1,20 \u{20AC}".into());
        let document = ReceiptDocument::OrderReceipt(order);
        for (brand, charset, page) in [
            (crate::printers::PrinterBrand::Unknown, "PC437_USA", None),
            (crate::printers::PrinterBrand::Epson, "UNKNOWN", None),
            (crate::printers::PrinterBrand::Epson, "PC437_USA", Some(66)),
        ] {
            let cfg = LayoutConfig {
                template: ReceiptTemplate::Classic,
                detected_brand: brand,
                character_set: charset.into(),
                escpos_code_page: page,
                decimal_comma: true,
                ..LayoutConfig::default()
            };
            let out = render_escpos(&document, &cfg);
            assert!(String::from_utf8_lossy(&out.bytes).contains("WOLT collect 1,20 EUR"));
            assert!(!out.bytes.contains(&0xD5));
        }
    }

    #[test]
    fn raster_euro_suffix_draws_ink_in_regular_and_bold_fonts() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let fonts = cached_raster_fonts();
        assert!(fonts.supports_char('\u{20AC}'));
        for weight in [RasterTextWeight::Regular, RasterTextWeight::Bold] {
            let mut canvas = TtfReceiptComposer::try_new(&cfg).unwrap();
            let style = RasterTextStyle {
                weight,
                ..canvas.preset.item_style
            };
            let prefix = "1,20 ";
            let euro_x = canvas.text_width(prefix, style) + 10;
            let y = canvas.y;
            canvas.draw_text_at_position(prefix, 10, style, y);
            let before = canvas.image.clone();
            canvas.draw_text_at_position("\u{20AC}", euro_x, style, y);
            assert!(canvas.image.enumerate_pixels().any(|(x, y, pixel)|
                x >= euro_x as u32 && pixel[0] < before.get_pixel(x, y)[0]
            ), "euro glyph must add ink after the amount");
        }
        let out = render_escpos(&euro_order_document(), &cfg);
        assert_eq!(out.body_mode, EscPosBodyMode::RasterExact);
        assert!(out
            .warnings
            .iter()
            .all(|warning| warning.code != "raster_exact_fallback"));
    }

    #[test]
    fn euro_symbol_kept_for_supported_layout_combo() {
        let symbol = normalize_currency_symbol_for_layout(
            " \u{20AC}",
            "PC737_GREEK",
            Some(15),
            crate::printers::PrinterBrand::Star,
        );
        assert_eq!(symbol, " \u{20AC}");
    }

    #[test]
    fn euro_symbol_falls_back_to_ascii_for_unsupported_layout_combo() {
        let symbol = normalize_currency_symbol_for_layout(
            " \u{20AC}",
            "CP66_GREEK",
            Some(66),
            crate::printers::PrinterBrand::Unknown,
        );
        assert_eq!(symbol, " EUR");
    }

    #[test]
    fn raster_exact_ttf_embedded_fonts_cover_greek_accented_text() {
        let fonts = RasterFonts::load().expect("embedded Noto Serif fonts must load");
        assert_eq!(
            fonts.missing_glyphs(
                "\u{03A4}\u{03CD}\u{03C0}\u{03BF}\u{03C2}",
                RasterTextWeight::Regular
            ),
            0
        );
        assert_eq!(
            fonts.missing_glyphs(
                "\u{0395}\u{03C5}\u{03C7}\u{03B1}\u{03C1}\u{03B9}\u{03C3}\u{03C4}\u{03BF}\u{03CD}\u{03BC}\u{03B5} \u{03B3}\u{03B9}\u{03B1} \u{03C4}\u{03B7}\u{03BD} \u{03C0}\u{03C1}\u{03BF}\u{03C4}\u{03AF}\u{03BC}\u{03B7}\u{03C3}\u{03B7}!",
                RasterTextWeight::Regular,
            ),
            0
        );
    }

    #[test]
    fn raster_fonts_sanitize_drops_emoji_and_keeps_greek() {
        let fonts = RasterFonts::load().expect("embedded Noto Serif fonts must load");
        let (text, touched) = fonts.sanitize_for_font(
            "\u{03C0}\u{03AC}\u{03C1}\u{03C4}\u{03B5} \u{03BC}\u{03B5} \u{03C4}\u{03B7}\u{03BB}\u{03AD}\u{03C6}\u{03C9}\u{03BD}\u{03BF} \u{1FAF6}",
            RasterTextWeight::Regular,
        );
        assert_eq!(text.trim_end(), "\u{03C0}\u{03AC}\u{03C1}\u{03C4}\u{03B5} \u{03BC}\u{03B5} \u{03C4}\u{03B7}\u{03BB}\u{03AD}\u{03C6}\u{03C9}\u{03BD}\u{03BF}");
        assert_eq!(touched, 1);

        // A script the font has no glyphs for keeps its shape as «?», so a
        // name is still visibly a name rather than vanishing.
        let (text, touched) =
            fonts.sanitize_for_font("\u{4F60}\u{597D} 12", RasterTextWeight::Bold);
        assert_eq!(text, "?? 12");
        assert_eq!(touched, 2);

        // Everything the receipt normally carries passes through untouched.
        let (text, touched) =
            fonts.sanitize_for_font("Club sandwich 6,80 €", RasterTextWeight::Regular);
        assert_eq!(text, "Club sandwich 6,80 €");
        assert_eq!(touched, 0);
    }

    #[test]
    fn classic_customer_raster_exact_survives_an_emoji_in_the_platform_note() {
        // Live 06/09/2026, efood #4854: one 🫶 in the customer's note and the
        // whole slip fell back to text mode. The raster slip must survive it.
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "el".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let note = "\u{0395}\u{03C0}\u{03B5}\u{03B9}\u{03B4}\u{03AE} \u{03C4}\u{03BF} \u{03BA}\u{03BF}\u{03C5}\u{03B4}\u{03BF}\u{03CD}\u{03BD}\u{03B9} \u{03B4}\u{03B5} \u{03BB}\u{03B5}\u{03B9}\u{03C4}\u{03BF}\u{03C5}\u{03C1}\u{03B3}\u{03B5}\u{03AF} \u{03C0}\u{03AC}\u{03C1}\u{03C4}\u{03B5} \u{03BC}\u{03B5} \u{03C4}\u{03B7}\u{03BB}\u{03AD}\u{03C6}\u{03C9}\u{03BD}\u{03BF} \u{1FAF6}";
        for platform_slip in [
            None,
            Some(PlatformSlipInfo {
                plugin: "efood".to_string(),
                external_order_id: Some("694631478".to_string()),
                short_code: Some("4854".to_string()),
                payment_method: Some("cod".to_string()),
                ..PlatformSlipInfo::default()
            }),
        ] {
            let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
                order_number: "EFOOD-1788723255285-94631478".to_string(),
                order_type: "delivery".to_string(),
                created_at: "2026-09-06T19:14:00Z".to_string(),
                customer_name: Some("\u{03A0}\u{0391}\u{039D}\u{0391}\u{0393}\u{0399}\u{03A9}\u{03A4}\u{0397}\u{03A3}".to_string()),
                delivery_address: Some("\u{039C}\u{03B1}\u{03BA}\u{03B5}\u{03B4}\u{03BF}\u{03BD}\u{03AF}\u{03B1}\u{03C2} 61".to_string()),
                order_notes: vec![note.to_string()],
                items: vec![ReceiptItem {
                    name: "\u{03A6}\u{03C4}\u{03B9}\u{03AC}\u{03BE}\u{03C4}\u{03B5} \u{03C4}\u{03B7} \u{03B4}\u{03B9}\u{03BA}\u{03AE} \u{03C3}\u{03B1}\u{03C2} \u{03B3}\u{03BB}\u{03C5}\u{03BA}\u{03B9}\u{03AC} \u{03BA}\u{03C1}\u{03AD}\u{03C0}\u{03B1} \u{1FAF6}".to_string(),
                    quantity: 1.0,
                    total: 6.5,
                    ..ReceiptItem::default()
                }],
                platform_slip,
                ..OrderReceiptDoc::default()
            });
            let out = render_escpos(&doc, &cfg);
            assert_eq!(
                out.body_mode,
                EscPosBodyMode::RasterExact,
                "a glyph the font lacks must never push the slip into text mode"
            );
            assert!(
                out.warnings
                    .iter()
                    .all(|w| w.code != "raster_exact_fallback"),
                "no text fallback warning: {:?}",
                out.warnings
            );
        }
    }

    #[test]
    fn raster_exact_preset_uses_larger_total_text_than_body() {
        let preset = raster_exact_preset_for_paper(PaperWidth::Mm80);
        assert!(preset.item_style.size_px >= 24.0);
        assert!(preset.total_style.size_px > preset.item_style.size_px);
        assert!(preset.top_inset >= 16);
    }

    #[test]
    fn raster_exact_large_readability_scales_text_up() {
        let normal_cfg = LayoutConfig {
            paper_width: PaperWidth::Mm80,
            ..LayoutConfig::default()
        };
        let large_cfg = LayoutConfig {
            paper_width: PaperWidth::Mm80,
            font_type: FontType::A,
            layout_density: LayoutDensity::Balanced,
            header_emphasis: HeaderEmphasis::Strong,
            ..LayoutConfig::default()
        };
        let normal = raster_exact_preset_for_layout(&normal_cfg);
        let large = raster_exact_preset_for_layout(&large_cfg);
        assert!(large.item_style.size_px > normal.item_style.size_px);
        assert!(large.total_style.size_px > normal.total_style.size_px);
    }

    #[test]
    fn total_label_text_includes_discount_percentage() {
        let line = TotalsLine {
            label: "Discount".to_string(),
            amount: -1.4,
            emphasize: false,
            discount_percent: Some(10.0),
        };
        assert_eq!(total_label_text("en", &line), "Discount (10%)");
        assert_eq!(total_label_text("el", &line), "Έκπτωση (10%)");
    }

    #[test]
    fn box_platform_logo_asset_is_monochrome_and_compact() {
        let logo = image::load_from_memory(BOX_LOGO_PNG)
            .expect("official BOX asset decodes")
            .to_rgba8();
        assert_eq!(logo.dimensions(), (320, 320));
        assert!(logo
            .pixels()
            .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2] && pixel[3] == 255));
        assert!(
            logo.pixels().any(|pixel| pixel[0] == 0),
            "black official mark"
        );
        assert_eq!(
            logo.get_pixel(0, 0).0,
            [255, 255, 255, 255],
            "white, never orange, background"
        );
        assert!(platform_logo_image(" BOX ").is_some());
        for width in [384, 576, 832] {
            assert!(platform_logo_width("box", width) <= 144);
            assert_eq!(
                platform_logo_width("efood", width),
                (width as f32 * 0.62) as i32
            );
            assert_eq!(
                platform_logo_width("wolt", width),
                (width as f32 * 0.62) as i32
            );
        }
    }

    fn box_platform_receipt_fixture() -> OrderReceiptDoc {
        OrderReceiptDoc {
            order_number: "B100".to_string(),
            order_type: "delivery".to_string(),
            status: "confirmed".to_string(),
            created_at: "2026-11-12T12:05:00Z".to_string(),
            customer_name: Some("Test customer".to_string()),
            delivery_address: Some("Μυτιλήνης 4, Περιστέρι, 12132".to_string()),
            status_label: Some("TEST ORDER · BOX".to_string()),
            items: vec![ReceiptItem {
                name: "Espresso".to_string(),
                quantity: 1.0,
                total: 1.0,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 1.0,
                emphasize: true,
                ..TotalsLine::default()
            }],
            platform_slip: Some(PlatformSlipInfo {
                plugin: "box".to_string(),
                external_order_id: Some("BOX-REFERENCE-123".to_string()),
                payment_method: Some("cash".to_string()),
                is_test: true,
                ..PlatformSlipInfo::default()
            }),
            ..OrderReceiptDoc::default()
        }
    }

    #[test]
    fn box_platform_slip_raster_preview_uses_official_mark() {
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80, PaperWidth::Mm112] {
            let cfg = LayoutConfig {
                template: ReceiptTemplate::Classic,
                paper_width,
                language: "el".to_string(),
                organization_name: "ΚΑΤΑΣΤΗΜΑ".to_string(),
                classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
                show_logo: false,
                ..LayoutConfig::default()
            };
            let document = ReceiptDocument::OrderReceipt(box_platform_receipt_fixture());
            let printed = render_escpos(&document, &cfg);
            assert_eq!(printed.body_mode, EscPosBodyMode::RasterExact);
            assert!(!printed
                .warnings
                .iter()
                .any(|warning| warning.code == "raster_exact_fallback"));
            let (preview, _) = render_classic_raster_exact_preview_data_url(&document, &cfg)
                .expect("BOX preview renders");
            let png = BASE64_STANDARD
                .decode(preview.strip_prefix("data:image/png;base64,").unwrap())
                .unwrap();
            let image = image::load_from_memory(&png).expect("BOX preview PNG");
            assert!(image.height() > 400);
            assert_eq!(
                image.width(),
                u32::from(default_printable_width_dots_for_paper(paper_width))
            );
            if matches!(paper_width, PaperWidth::Mm80) {
                if let Some(path) = std::env::var_os("BOX_RECEIPT_PREVIEW_OUT") {
                    std::fs::write(path, &png).expect("save requested BOX preview");
                }
            }
        }
    }

    #[test]
    fn box_platform_slip_text_and_html_preserve_logo_and_reference() {
        for template in [ReceiptTemplate::Classic, ReceiptTemplate::Modern] {
            for star in [false, true] {
                let cfg = LayoutConfig {
                    template,
                    language: "en".to_string(),
                    character_set: "PC737_GREEK".to_string(),
                    emulation_mode: if star {
                        ReceiptEmulationMode::StarLine
                    } else {
                        ReceiptEmulationMode::Auto
                    },
                    classic_customer_render_mode: ClassicCustomerRenderMode::Text,
                    show_logo: false,
                    ..LayoutConfig::default()
                };
                for document in [
                    ReceiptDocument::OrderReceipt(box_platform_receipt_fixture()),
                    ReceiptDocument::DeliverySlip(box_platform_receipt_fixture()),
                ] {
                    let output = render_escpos(&document, &cfg);
                    let raster_start: &[u8] = if star {
                        &[0x1b, b'*', b'r', b'A']
                    } else {
                        &[0x1d, b'v', b'0']
                    };
                    assert!(output
                        .bytes
                        .windows(raster_start.len())
                        .any(|bytes| bytes == raster_start));
                    let text = String::from_utf8_lossy(&output.bytes);
                    assert!(text.contains("BOX-REFERENCE-123"));
                    assert!(text.contains("TEST ORDER"));
                    if star {
                        let raster_end = output
                            .bytes
                            .windows(4)
                            .position(|bytes| bytes == [0x1b, b'*', b'r', b'B'])
                            .unwrap()
                            + 4;
                        assert!(
                            output.bytes[raster_end..]
                                .windows(4)
                                .any(|bytes| bytes == [0x1b, 0x1d, 0x74, 15]),
                            "restore Greek page after Star raster reset"
                        );
                    }
                    let html = render_html(&document, &cfg);
                    assert!(html.contains("alt=\"BOX\""));
                    assert!(html.contains(&BASE64_STANDARD.encode(BOX_LOGO_PNG)));
                    assert!(html.contains("BOX-REFERENCE-123"));
                }
            }
        }
    }

    #[test]
    fn b449_box_comment_is_bold_labelled_once_and_keeps_its_case_and_lines() {
        let cfg = LayoutConfig {
            language: "el".into(),
            character_set: "PC737_GREEK".into(),
            decimal_comma: true,
            ..LayoutConfig::default()
        };
        let mut doc = box_platform_receipt_fixture();
        doc.order_number = "B449".into();
        doc.platform_slip.as_mut().unwrap().short_code = Some("B449".into());

        for (input, printed) in [
            ("Όπως ανεβαίνετε αριστερά", "Όπως ανεβαίνετε αριστερά"),
            ("όπως ανεβαίνετε αριστερά", "Όπως ανεβαίνετε αριστερά"),
            ("όπως  ανεβαίνετε\nαριστερά", "Όπως  ανεβαίνετε\nαριστερά"),
            ("«όπως ανεβαίνετε»", "«όπως ανεβαίνετε»"),
        ] {
            doc.order_notes = vec![input.into()];
            let mut expected = EscPosBuilder::new().with_greek();
            expected.bold(true).text("Σχόλια:").lf();
            for line in printed.lines() {
                expected.with_platform_text(|builder| {
                    builder.text(line).lf();
                });
            }
            expected
                .bold(false)
                .text(&"-".repeat(cfg.paper_width.chars()))
                .lf();
            let expected = expected.build();
            for document in [
                ReceiptDocument::OrderReceipt(doc.clone()),
                ReceiptDocument::DeliverySlip(doc.clone()),
            ] {
                let bytes = render_escpos(&document, &cfg).bytes;
                assert_eq!(count_sequence(&bytes, &expected), 1);
                assert_eq!(platform_comment(&doc, "el").as_deref(), Some(printed));
                for template in [ReceiptTemplate::Classic, ReceiptTemplate::Modern] {
                    let html = render_html(
                        &document,
                        &LayoutConfig {
                            template,
                            ..cfg.clone()
                        },
                    );
                    let block = format!("<strong>Σχόλια:<br>{printed}</strong>");
                    assert_eq!(html.matches("Σχόλια:").count(), 1);
                    assert!(html.contains(&block));
                    assert!(html.find("B449").unwrap() < html.find(&block).unwrap());
                    assert!(html.find(&block).unwrap() < html.find("Μυτιλήνης").unwrap());
                }
            }
        }

        // A caller that already uses bold retains it through the separator.
        let mut builder = EscPosBuilder::new();
        builder.bold(true);
        doc.order_notes = vec!["ring".into()];
        emit_platform_order_notes(&mut builder, &doc, "en", 12);
        assert_eq!(
            builder.build().as_slice(),
            b"\x1bE\x01Comments:\nRing\n------------\n"
        );
    }

    #[test]
    fn fix_win9_large_platform_comment_keeps_last_item_and_total_on_every_path() {
        let mut doc = box_platform_receipt_fixture();
        doc.items.last_mut().unwrap().name = "Last item".into();
        doc.totals.last_mut().unwrap().amount = 37.51;
        // Exactly 2,000 characters. Repeated short lines also overflow an
        // uncapped raster on wide paper.
        doc.order_notes = vec!["α\n".repeat(1000)];
        let mut without_comment = doc.clone();
        without_comment.order_notes.clear();
        let mut with_different_total = doc.clone();
        with_different_total.totals.last_mut().unwrap().label = "Total marker".into();
        let mut with_different_item = doc.clone();
        with_different_item.items.last_mut().unwrap().name = "Different".into();
        let document = ReceiptDocument::OrderReceipt(doc);
        let baseline = ReceiptDocument::OrderReceipt(without_comment);
        for paper_width in [PaperWidth::Mm58, PaperWidth::Mm80] {
            let cfg = LayoutConfig {
                paper_width,
                printable_width_dots: default_printable_width_dots_for_paper(paper_width),
                language: "el".into(),
                character_set: "PC737_GREEK".into(),
                decimal_comma: true,
                ..Default::default()
            };
            for render in [
                render_classic_customer_raster_exact_ttf,
                render_classic_customer_raster_exact_bitmap,
            ] {
                let reference = render(&baseline, &cfg).unwrap();
                let actual = render(&document, &cfg).unwrap();
                assert!(actual.height() > reference.height());
                assert!(actual.height() - reference.height() < 1000);
                for changed in [&with_different_item, &with_different_total] {
                    let changed =
                        render(&ReceiptDocument::OrderReceipt(changed.clone()), &cfg).unwrap();
                    assert_ne!(actual, changed, "the item and total both reach the paper");
                }
            }
            let html = render_html(&document, &cfg);
            assert!(html.contains("…</strong>"));
            assert!(html.contains("Last item"));
            assert!(html.contains("ΣΥΝΟΛΟ"));
            let bytes = render_escpos(&document, &cfg).bytes;
            assert!(count_sequence(&bytes, b"...\n") > 0);
            assert!(count_sequence(&bytes, b"Last item") > 0);
            let mut total = EscPosBuilder::new().with_greek();
            total.text("ΣΥΝΟΛΟ");
            assert!(count_sequence(&bytes, &total.build()) > 0);
        }
    }

    #[test]
    fn box_comment_raster_paths_preserve_case_and_lines_and_skip_empty_blocks() {
        let cfg = LayoutConfig {
            language: "el".into(),
            ..LayoutConfig::default()
        };
        let doc = box_platform_receipt_fixture();
        let receipt = |comment: Option<&str>| {
            let mut doc = doc.clone();
            doc.order_notes = comment.into_iter().map(str::to_owned).collect();
            ReceiptDocument::OrderReceipt(doc)
        };
        for render in [
            render_classic_customer_raster_exact_ttf,
            render_classic_customer_raster_exact_bitmap,
        ] {
            let baseline = render(&receipt(None), &cfg).unwrap();
            let empty = render(&receipt(Some("")), &cfg).unwrap();
            assert_eq!(empty, baseline);
            let one = render(&receipt(Some("όπως ανεβαίνετε")), &cfg).unwrap();
            let capitalized = render(&receipt(Some("Όπως ανεβαίνετε")), &cfg).unwrap();
            let uppercase = render(&receipt(Some("ΌΠΩΣ ΑΝΕΒΑΊΝΕΤΕ")), &cfg).unwrap();
            assert_eq!(one, capitalized);
            assert_ne!(one, uppercase);
            assert!(one.height() > baseline.height());
            let two = render(&receipt(Some("όπως ανεβαίνετε\nαριστερά")), &cfg).unwrap();
            assert!(two.height() > one.height());
        }

        let mut builder = EscPosBuilder::new();
        let empty_doc = match receipt(Some("")) {
            ReceiptDocument::OrderReceipt(doc) => doc,
            _ => unreachable!(),
        };
        emit_platform_order_notes(&mut builder, &empty_doc, "el", 42);
        assert!(
            builder.build().is_empty(),
            "the original empty block emitted no bytes"
        );
        let mut doc_with_register_note = empty_doc.clone();
        doc_with_register_note.order_notes = vec!["Till note".into()];
        let info = doc_with_register_note.platform_slip.as_mut().unwrap();
        info.platform_customer_note_count = Some(0);
        let mut builder = EscPosBuilder::new();
        emit_platform_order_notes(&mut builder, &doc_with_register_note, "en", 12);
        assert_eq!(builder.build().as_slice(), b"Till note\n------------\n");
        assert_eq!(
            render_escpos(&receipt(None), &cfg).bytes,
            render_escpos(&receipt(Some("")), &cfg).bytes,
        );
        assert_eq!(
            render_html(&receipt(None), &cfg),
            render_html(&receipt(Some("")), &cfg)
        );
    }

    #[test]
    fn box_slip_driver_tip_labels_and_greek_totals() {
        for (lang, tip, comments) in [
            ("el", "Φιλοδώρημα διανομέα", "Σχόλια:"),
            ("en", "Driver tip", "Comments:"),
            ("de", "Trinkgeld Fahrer", "Kommentare:"),
            ("fr", "Pourboire livreur", "Commentaires :"),
            ("it", "Mancia fattorino", "Commenti:"),
            ("sq", "Bakshish për korrierin", "Komente:"),
        ] {
            assert_eq!(receipt_label(lang, "Driver tip"), tip);
            assert_eq!(receipt_label(lang, "Comments:"), comments);
        }
        let mut doc = box_platform_receipt_fixture();
        doc.totals = [("Subtotal", 6.90), ("Driver tip", 0.75), ("TOTAL", 7.65)]
            .into_iter()
            .map(|(label, amount)| TotalsLine {
                label: label.into(),
                amount,
                emphasize: label == "TOTAL",
                ..TotalsLine::default()
            })
            .collect();
        let doc = ReceiptDocument::OrderReceipt(doc);
        let cfg = LayoutConfig {
            language: "el".into(),
            character_set: "PC737_GREEK".into(),
            decimal_comma: true,
            ..LayoutConfig::default()
        };
        let escpos = render_escpos(&doc, &cfg);
        let html = render_html(&doc, &cfg);
        for (label, amount) in [
            ("Υποσύνολο", "6,90"),
            ("Φιλοδώρημα διανομέα", "0,75"),
            ("ΣΥΝΟΛΟ", "7,65"),
        ] {
            let mut expected = EscPosBuilder::new().with_greek();
            expected.text(label);
            let expected = expected.build();
            let at = escpos
                .bytes
                .windows(expected.len())
                .position(|line| line == expected.as_slice())
                .unwrap();
            let printed_line = escpos.bytes[at..]
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap();
            assert_eq!(count_sequence(printed_line, amount.as_bytes()), 1);
            assert!(html.contains(&format!("{label}</td><td class=\"r\">{amount}")));
        }
        let mut builder = EscPosBuilder::new();
        builder.code_page(0);
        builder.with_platform_text(|builder| {
            builder.text("Bakshish për korrierin").lf();
        });
        assert_eq!(
            builder.build().as_slice(),
            b"\x1bt\x00Bakshish p\x1bt\x13\x89r korrierin\x1bt\x00\n"
        );
    }

    #[test]
    fn box_platform_receipt_prints_the_same_verbatim_note_for_each_item() {
        let mut doc = box_platform_receipt_fixture();
        doc.items[0].note = Some("Please Keep This Case".into());
        let mut other = doc.items[0].clone();
        other.name = "Tea".into();
        doc.items.push(other);
        let cfg = LayoutConfig {
            language: "en".into(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            show_logo: false,
            ..LayoutConfig::default()
        };
        let output = render_escpos(&ReceiptDocument::OrderReceipt(doc), &cfg);
        let expected = b"** Please Keep This Case\n";
        assert_eq!(
            output
                .bytes
                .windows(expected.len())
                .filter(|bytes| *bytes == expected)
                .count(),
            2
        );
    }

    #[test]
    fn non_box_platform_comments_and_empty_base_golden() {
        const BASE_ORDER_NOTES: &[u8] = b"------------------------------------------\n1 Espresso\n";
        let cfg = LayoutConfig {
            language: "el".into(),
            character_set: "PC737_GREEK".into(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        for provider in ["efood", "wolt"] {
            let mut doc = box_platform_receipt_fixture();
            let info = doc.platform_slip.as_mut().unwrap();
            info.plugin = provider.to_string();
            info.delivery_provider = Some("platform_delivery".into());
            doc.preserve_box_customer_notes = false;
            doc.order_notes.clear();
            let baseline = ReceiptDocument::OrderReceipt(doc.clone());
            doc.order_notes = vec!["  ".into()];
            let empty = ReceiptDocument::OrderReceipt(doc.clone());
            assert_eq!(
                render_escpos(&empty, &cfg).bytes,
                render_escpos(&baseline, &cfg).bytes
            );
            assert_eq!(render_html(&empty, &cfg), render_html(&baseline, &cfg));

            doc.order_notes.clear();
            doc.order_type = "pickup".into();
            doc.customer_name = None;
            doc.delivery_address = None;
            let mut builder = EscPosBuilder::new();
            emit_platform_slip_escpos(
                &mut builder,
                &doc,
                doc.platform_slip.as_ref().unwrap(),
                "en",
                "",
                42,
                false,
                false,
                None,
                &cfg,
            );
            assert_eq!(count_sequence(&builder.build(), BASE_ORDER_NOTES), 1);

            let expected_comment = "Όπως ανεβαίνετε\nαριστερά";
            let with_comment = |comment: &str| {
                let mut doc = match &baseline {
                    ReceiptDocument::OrderReceipt(doc) => doc.clone(),
                    _ => unreachable!(),
                };
                doc.order_notes = vec![comment.into()];
                ReceiptDocument::OrderReceipt(doc)
            };
            let actual = with_comment("όπως ανεβαίνετε\nαριστερά");
            let expected = with_comment(expected_comment);
            let mut expected_bytes = EscPosBuilder::new().with_greek();
            expected_bytes.with_platform_text(|builder| {
                builder.with_bold(|builder| {
                    builder
                        .text("Σχόλια:")
                        .lf()
                        .text("Όπως ανεβαίνετε")
                        .lf()
                        .text("αριστερά")
                        .lf();
                });
            });
            let comment_bytes = expected_bytes.build();
            let bytes = render_escpos(&actual, &cfg).bytes;
            assert_eq!(count_sequence(&bytes, &comment_bytes), 1);
            let code = b"BOX-REFERENCE-123";
            assert_eq!(count_sequence(&bytes, code), 1);
            assert!(
                bytes
                    .windows(code.len())
                    .position(|part| part == code)
                    .unwrap()
                    > bytes
                        .windows(comment_bytes.len())
                        .position(|part| part == comment_bytes.as_slice())
                        .unwrap()
            );
            assert!(render_html(&actual, &cfg)
                .contains("<strong>Σχόλια:<br>Όπως ανεβαίνετε\nαριστερά</strong>"));
            for render in [
                render_classic_customer_raster_exact_ttf,
                render_classic_customer_raster_exact_bitmap,
            ] {
                let base = render(&baseline, &cfg).unwrap();
                assert_eq!(render(&empty, &cfg).unwrap(), base);
                let commented = render(&actual, &cfg).unwrap();
                assert!(commented.height() > base.height());
                assert_eq!(commented, render(&expected, &cfg).unwrap());
                assert_ne!(
                    commented,
                    render(&with_comment("ΟΠΩΣ ΑΝΕΒΑΙΝΕΤΕ\nΑΡΙΣΤΕΡΑ"), &cfg).unwrap()
                );
            }
        }
    }

    #[test]
    fn box_platform_logo_keeps_other_platform_text_headers_unchanged() {
        let cfg = LayoutConfig {
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            show_logo: false,
            ..LayoutConfig::default()
        };
        for platform in ["efood", "wolt"] {
            let mut doc = box_platform_receipt_fixture();
            doc.platform_slip.as_mut().unwrap().plugin = platform.to_string();
            let document = ReceiptDocument::OrderReceipt(doc);
            let output = render_escpos(&document, &cfg);
            assert!(String::from_utf8_lossy(&output.bytes).contains(&platform.to_uppercase()));
            assert!(!output
                .bytes
                .windows(3)
                .any(|bytes| bytes == [0x1d, b'v', b'0']));
            assert!(!render_html(&document, &cfg).contains("alt=\"BOX\""));
        }
    }

    #[test]
    fn platform_slip_preview_renders_the_faithful_efood_layout() {
        // Rendered preview of the faithful slip, modeled on the founder's real
        // efood slips — saved to disk so a human can eyeball it before release.
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "el".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            organization_name: "ΚΑΤΑΣΤΗΜΑ".to_string(),
            store_address: Some("ΚΩΝΣΤΑΝΤΙΝΟΥΠΟΛΕΩΣ 62, 54641 ΘΕΣΣΑΛΟΝΙΚΗ".to_string()),
            store_phone: Some("2310-008763".to_string()),
            decimal_comma: true,
            ..LayoutConfig::default()
        };
        // Mirrors the 28/08 field slip (#25): build-your-own sandwich with a
        // long materials list, store driver, cash — the exact case whose
        // header, materials, and footer collided before the typography fix.
        let sandwich_materials = [
            "Ψωμί sandwich XL ψημένο",
            "Regato",
            "Emmental",
            "Λουκάνικο Φρανκφούρτης",
            "Κόκκινη πιπεριά",
            "Μαρούλι",
            "Μαγιονέζα light",
            "Πατάτες",
            "Αυγό",
        ];
        let doc = OrderReceiptDoc {
            order_id: "preview".to_string(),
            order_number: "EFOOD-1787-64656506".to_string(),
            order_type: "delivery".to_string(),
            status: "confirmed".to_string(),
            created_at: "2026-08-28T09:33:00+00:00".to_string(),
            customer_name: Some("epsylon bita".to_string()),
            customer_phone: Some("+306948128474".to_string()),
            delivery_address: Some("Λεωφόρος Ηρακλείου 409, 14122, Αθήνα".to_string()),
            items: vec![
                ReceiptItem {
                    name: "Κρέπα Merenda & φρέσκες φράουλες".to_string(),
                    quantity: 1.0,
                    total: 2.00,
                    ..ReceiptItem::default()
                },
                ReceiptItem {
                    name: "Φτιάξτε το δικό σας sandwich".to_string(),
                    quantity: 1.0,
                    total: 5.70,
                    customizations: sandwich_materials
                        .iter()
                        .map(|name| ReceiptCustomizationLine {
                            name: name.to_string(),
                            quantity: 1.0,
                            ..ReceiptCustomizationLine::default()
                        })
                        .collect(),
                    ..ReceiptItem::default()
                },
            ],
            totals: vec![
                TotalsLine {
                    label: "Subtotal".to_string(),
                    amount: 7.30,
                    emphasize: false,
                    ..TotalsLine::default()
                },
                TotalsLine {
                    label: "Delivery".to_string(),
                    amount: 0.50,
                    emphasize: false,
                    ..TotalsLine::default()
                },
                TotalsLine {
                    label: "TOTAL".to_string(),
                    amount: 7.80,
                    emphasize: true,
                    ..TotalsLine::default()
                },
            ],
            order_notes: vec!["ΚΩΔΙΚΟΣ ΠΑΡΑΓΓΕΛΙΑΣ: 64656506".to_string()],
            platform_slip: Some(PlatformSlipInfo {
                plugin: "efood".to_string(),
                external_order_id: Some("64656506".to_string()),
                short_code: Some("25".to_string()),
                payment_method: Some("cash".to_string()),
                prepaid: false,
                // Production reality: efood fleet — and NO carrier line may
                // print for it (founder, 29/08).
                delivery_provider: Some("platform_delivery".to_string()),
                is_test: true,
                // Accepted with 25' prep: the headline is the promised time.
                ready_at: Some("2026-08-28T09:58:00+00:00".to_string()),
                ..PlatformSlipInfo::default()
            }),
            ..OrderReceiptDoc::default()
        };
        let image =
            render_classic_customer_raster_exact_ttf(&ReceiptDocument::OrderReceipt(doc), &cfg)
                .expect("platform slip renders");
        assert!(image.height() > 400);
        let out = std::env::temp_dir().join("platform_slip_preview.png");
        image.save(&out).expect("save preview png");
        eprintln!("preview saved: {}", out.display());
    }

    #[test]
    fn z_report_platform_rows_split_fleet_and_own_driver() {
        let doc = ZReportDoc {
            platform_lines: vec![
                ZReportPlatformEntry {
                    platform: "efood".to_string(),
                    fleet_orders: 15,
                    fleet_amount: 134.30,
                    vendor_orders: 3,
                    vendor_cash: 15.30,
                    vendor_card: 32.70,
                    vendor_online: None,
                },
                ZReportPlatformEntry {
                    platform: "wolt".to_string(),
                    fleet_orders: 18,
                    fleet_amount: 180.75,
                    ..ZReportPlatformEntry::default()
                },
            ],
            ..ZReportDoc::default()
        };

        let (rows, total) = z_report_platform_rows(&doc, "el");
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "EFOOD ×15",
                "EFOOD ×3 · Μετρητά",
                "EFOOD · Κάρτα",
                "WOLT ×18",
            ]
        );
        assert!((total - (134.30 + 15.30 + 32.70 + 180.75)).abs() < 0.001);

        // Card-only own-driver platform: the order count rides the card row.
        let card_only = ZReportDoc {
            platform_lines: vec![ZReportPlatformEntry {
                platform: "box".to_string(),
                vendor_orders: 2,
                vendor_card: 21.00,
                ..ZReportPlatformEntry::default()
            }],
            ..ZReportDoc::default()
        };
        let (rows, total) = z_report_platform_rows(&card_only, "el");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label, "BOX ×2 · Κάρτα");
        assert!((total - 21.00).abs() < 0.001);
    }

    /// Founder, 20/12/2026: «οι πλατφόρμες δεν αναγράφονται στο Ζ». Thirteen
    /// BOX orders of 19/12/2026, all paid online and carried by the store's own
    /// drivers, printed «BOX ×13 · Μετρητά 0,00», and the section's total was
    /// short by their 151.00.
    #[test]
    fn z_report_platform_rows_show_own_driver_orders_paid_online() {
        let rows = |entries: Vec<ZReportPlatformEntry>, language: &str| {
            let doc = ZReportDoc {
                platform_lines: entries,
                ..ZReportDoc::default()
            };
            let (rows, total) = z_report_platform_rows(&doc, language);
            let rows: Vec<(String, f64)> = rows
                .into_iter()
                .map(|row| (row.label, row.amount))
                .collect();
            (rows, crate::money::Cents::round_half_even(total).as_i64())
        };
        let online_only = ZReportPlatformEntry {
            platform: "box".to_string(),
            vendor_orders: 13,
            vendor_online: Some(151.0),
            ..ZReportPlatformEntry::default()
        };
        let fleet = |platform: &str, orders: i64, amount: f64| ZReportPlatformEntry {
            platform: platform.to_string(),
            fleet_orders: orders,
            fleet_amount: amount,
            vendor_online: Some(0.0),
            ..ZReportPlatformEntry::default()
        };
        assert_eq!(
            rows(
                vec![
                    online_only.clone(),
                    fleet("efood", 37, 447.35),
                    fleet("wolt", 33, 397.01)
                ],
                "el"
            ),
            (
                vec![
                    ("BOX ×13 · Κάρτα online".to_string(), 151.0),
                    ("EFOOD ×37".to_string(), 447.35),
                    ("WOLT ×33".to_string(), 397.01),
                ],
                99536
            )
        );

        // Every method once, the count on the first line only.
        let mixed = ZReportPlatformEntry {
            vendor_orders: 15,
            vendor_cash: 8.4,
            vendor_card: 6.6,
            ..online_only.clone()
        };
        assert_eq!(
            rows(vec![mixed], "en"),
            (
                vec![
                    ("BOX ×15 · Cash".to_string(), 8.4),
                    ("BOX · Card".to_string(), 6.6),
                    ("BOX · Card Online".to_string(), 151.0),
                ],
                16600
            )
        );

        // A Z closed before the figure existed prints as it was stored, and
        // orders that brought in nothing stay visible.
        for vendor_online in [None, Some(0.0)] {
            let nothing = ZReportPlatformEntry {
                vendor_online,
                ..online_only.clone()
            };
            assert_eq!(
                rows(vec![nothing], "el"),
                (vec![("BOX ×13 · Μετρητά".to_string(), 0.0)], 0)
            );
        }
    }

    #[test]
    fn z_report_platforms_preview_renders_the_new_section() {
        // Rendered Z-slip preview with the new ΠΛΑΤΦΟΡΜΕΣ section — saved to
        // disk so the founder can approve the layout before release
        // (slip-visual rule: approve before commit).
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "el".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            organization_name: "ΚΑΤΑΣΤΗΜΑ".to_string(),
            decimal_comma: true,
            ..LayoutConfig::default()
        };
        let doc = ZReportDoc {
            report_id: "z-preview".to_string(),
            report_date: "2026-09-01".to_string(),
            total_orders: 117,
            gross_sales: 1016.94,
            net_sales: 1016.94,
            cash_sales: 272.58,
            card_sales: 755.06,
            expenses_total: 130.0,
            staff_payments_total: 129.0,
            expense_lines: vec![
                ZReportExpenseEntry {
                    reason: "ΠΙΤΣΕΣ".to_string(),
                    amount: 50.0,
                    ..ZReportExpenseEntry::default()
                },
                ZReportExpenseEntry {
                    reason: "ΓΑΛΑ".to_string(),
                    amount: 27.50,
                    ..ZReportExpenseEntry::default()
                },
            ],
            staff_payment_lines: vec![ZReportStaffPaymentEntry {
                staff_name: "Τάσος Μαλεζίδης".to_string(),
                role: "driver".to_string(),
                amount: 36.0,
                ..ZReportStaffPaymentEntry::default()
            }],
            platform_lines: vec![
                ZReportPlatformEntry {
                    platform: "efood".to_string(),
                    fleet_orders: 15,
                    fleet_amount: 134.30,
                    vendor_orders: 3,
                    vendor_cash: 15.30,
                    vendor_card: 32.70,
                    vendor_online: None,
                },
                ZReportPlatformEntry {
                    platform: "wolt".to_string(),
                    fleet_orders: 18,
                    fleet_amount: 180.75,
                    ..ZReportPlatformEntry::default()
                },
            ],
            ..ZReportDoc::default()
        };
        let image =
            render_classic_non_customer_raster_exact_ttf(&ReceiptDocument::ZReport(doc), &cfg)
                .expect("z report renders");
        assert!(image.height() > 400);
        let out = std::env::temp_dir().join("z_platforms_preview.png");
        image.save(&out).expect("save z preview png");
        eprintln!("preview saved: {}", out.display());
    }

    #[test]
    fn split_combined_address_extracts_postal_and_city() {
        // The efood combined string: street stays, postal + city split out.
        let (street, postal, city) = split_combined_address("Λεωφόρος Ηρακλείου 409, 14122, Αθήνα");
        assert_eq!(street, "Λεωφόρος Ηρακλείου 409");
        assert_eq!(postal.as_deref(), Some("14122"));
        assert_eq!(city.as_deref(), Some("Αθήνα"));

        // Spaced postal («141 22») still counts as one 5-digit code.
        let (street, postal, city) = split_combined_address("Τσιμισκή 10, 546 24, Θεσσαλονίκη");
        assert_eq!(street, "Τσιμισκή 10");
        assert_eq!(postal.as_deref(), Some("54624"));
        assert_eq!(city.as_deref(), Some("Θεσσαλονίκη"));

        // No postal token → nothing is eaten: district names stay put.
        let (street, postal, city) = split_combined_address("Παπάφη 100, Νέα Ελβετία");
        assert_eq!(street, "Παπάφη 100, Νέα Ελβετία");
        assert_eq!(postal, None);
        assert_eq!(city, None);
    }

    #[test]
    fn wolt_slip_only_prints_provided_recipient_fields() {
        let mut doc = OrderReceiptDoc {
            order_type: "delivery".into(),
            customer_name: Some("Test Recipient".into()),
            platform_slip: Some(PlatformSlipInfo {
                plugin: "wolt".into(),
                delivery_provider: Some("platform_delivery".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let expected = vec![("Customer".to_owned(), "Test Recipient".to_owned())];
        assert_eq!(platform_delivery_lines(&doc, "en"), expected);
        assert_eq!(delivery_slip_info_lines(&doc, "en"), expected);
        let cfg = LayoutConfig {
            language: "en".into(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..Default::default()
        };
        for document in [
            ReceiptDocument::DeliverySlip(doc.clone()),
            ReceiptDocument::OrderReceipt(doc.clone()),
        ] {
            let html = render_html(&document, &cfg);
            assert!(html.contains("Test Recipient"));
            assert!(
                !html.contains(">Floor<")
                    && !html.contains(">Address<")
                    && !html.contains(">Phone<")
            );
            let text = render_escpos(&document, &cfg).bytes;
            assert!(String::from_utf8_lossy(&text).contains("Test Recipient"));
            for missing in ["Address:", "Phone:", "Floor:"] {
                assert!(!String::from_utf8_lossy(&text).contains(missing));
            }
        }
        doc.platform_slip.as_mut().unwrap().delivery_provider = Some("vendor_delivery".into());
        doc.delivery_address = Some("Street 4".into());
        doc.name_on_ringer = Some("Bell surname".into());
        let own = platform_delivery_lines(&doc, "en");
        assert!(
            own.iter().any(|(_, v)| v == "Street 4")
                && own.iter().any(|(_, v)| v == "Bell surname")
        );
        doc.customer_name = None;
        doc.delivery_address = None;
        doc.name_on_ringer = None;
        assert!(platform_delivery_lines(&doc, "en").is_empty());
        doc.platform_slip.as_mut().unwrap().plugin = "efood".into();
        assert_eq!(platform_delivery_lines(&doc, "en").len(), 7);
    }

    #[test]
    fn platform_delivery_lines_keep_the_address_row_street_only() {
        let doc = OrderReceiptDoc {
            order_type: "delivery".to_string(),
            customer_name: Some("epsylon bita".to_string()),
            customer_phone: Some("+306948128474".to_string()),
            delivery_address: Some("Λεωφόρος Ηρακλείου 409, 14122, Αθήνα".to_string()),
            ..OrderReceiptDoc::default()
        };
        let lines = platform_delivery_lines(&doc, "el");
        let by_label = |label: &str| {
            lines
                .iter()
                .find(|(l, _)| l == label)
                .map(|(_, v)| v.clone())
                .expect("label present")
        };
        // All seven rows always print on delivery, in the founder's order.
        assert_eq!(lines.len(), 7, "full contact form: {lines:?}");
        assert_eq!(by_label("Διεύθυνση"), "Λεωφόρος Ηρακλείου 409");
        assert_eq!(by_label("Πόλη"), "Αθήνα");
        assert_eq!(by_label("Τ.Κ."), "14122");
        assert_eq!(by_label("Όροφος"), "");
        assert_eq!(by_label("Κουδούνι"), "");
    }

    #[test]
    fn customization_display_localizes_little_suffix() {
        let line = ReceiptCustomizationLine {
            name: "Merenda".to_string(),
            quantity: 1.0,
            is_without: false,
            is_little: true,
            price: None,
        };
        assert!(customization_display("en", &line, false).contains("(Little)"));
        assert!(customization_display("el", &line, false).contains("(Λίγο)"));
    }

    #[test]
    fn classic_customer_raster_exact_returns_raster_body_mode() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            footer_text: Some("Thank you".to_string()),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "ORD-20260303-00019".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:27:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![
                TotalsLine {
                    label: "Subtotal".to_string(),
                    amount: 9.2,
                    emphasize: false,
                    discount_percent: None,
                },
                TotalsLine {
                    label: "TOTAL".to_string(),
                    amount: 9.2,
                    emphasize: true,
                    discount_percent: None,
                },
            ],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 10.0,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert_eq!(out.body_mode, EscPosBodyMode::RasterExact);
        assert!(count_sequence(&out.bytes, &[0x1D, b'v', b'0']) >= 1);
    }

    #[test]
    fn classic_customer_raster_exact_uses_star_raster_when_star_line_mode() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            emulation_mode: ReceiptEmulationMode::StarLine,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "ORD-STAR-00019".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:27:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert_eq!(out.body_mode, EscPosBodyMode::RasterExact);
        // Star printers must use Star raster (ESC * r A), not GS v 0.
        assert!(
            count_sequence(&out.bytes, &[0x1B, b'*', b'r', b'A']) >= 1,
            "expected Star raster mode (ESC * r A) for Star Line Mode"
        );
        assert_eq!(
            count_sequence(&out.bytes, &[0x1D, b'v', b'0', 0x00]),
            0,
            "GS v 0 should not be used for Star printers"
        );
    }

    #[test]
    fn checkout_currency_is_original_in_html_and_escpos_and_unknown_never_defaults() {
        let cfg = LayoutConfig {
            currency_symbol: " USD".to_string(),
            template: ReceiptTemplate::Modern,
            ..LayoutConfig::default()
        };
        for currency in [Some("CHF".to_string()), None] {
            let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
                currency: currency.clone(),
                role_type: "cashier".to_string(),
                staff_name: "Maria".to_string(),
                opening_amount: 10.0,
                expected_amount: Some(10.0),
                closing_amount: Some(10.0),
                ..ShiftCheckoutDoc::default()
            });
            let expected = if currency.is_some() { "CHF" } else { "?" };
            let html = render_html(&doc, &cfg);
            assert!(html.contains(expected));
            assert!(!html.contains("USD"));
            assert!(!html.contains("EUR"));
            let rendered = render_escpos(&doc, &cfg);
            let text = String::from_utf8_lossy(&rendered.bytes);
            assert!(text.contains(expected));
            assert!(!text.contains("USD"));
            let recorded = document_layout(&doc, &cfg);
            assert_eq!(recorded.currency_symbol.trim(), expected);
        }
    }

    #[test]
    fn classic_shift_checkout_raster_exact_returns_raster_body_mode() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-001".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Test Staff".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert_eq!(out.body_mode, EscPosBodyMode::RasterExact);
        assert!(count_sequence(&out.bytes, &[0x1D, b'v', b'0']) >= 1);
    }

    #[test]
    fn classic_shift_checkout_raster_exact_expands_for_driver_delivery_rows() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let base_driver_doc = ReceiptDocument::ShiftCheckout(sample_driver_shift_checkout_doc());
        let deliveries_driver_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            driver_deliveries: vec![DriverDeliveryLine {
                order_number: "00077".to_string(),
                box_order_label: None,
                delivery_address: Some("Test Street 7".to_string()),
                total_amount: 24.0,
                payment_method: "cash".to_string(),
                cash_collected: 24.0,
                delivery_fee: 0.0,
                tip_amount: 0.0,
                status: "completed".to_string(),
            }],
            ..sample_driver_shift_checkout_doc()
        });

        let driver_out = render_escpos(&deliveries_driver_doc, &cfg);
        let base_image = render_classic_non_customer_raster_exact_ttf(&base_driver_doc, &cfg)
            .expect("render base driver raster image");
        let deliveries_image =
            render_classic_non_customer_raster_exact_ttf(&deliveries_driver_doc, &cfg)
                .expect("render driver raster image with deliveries");

        assert_eq!(driver_out.body_mode, EscPosBodyMode::RasterExact);
        assert!(
            deliveries_image.height() > base_image.height(),
            "driver raster receipt should grow when delivery rows are rendered"
        );
    }

    #[test]
    fn classic_z_report_raster_exact_returns_raster_body_mode() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            report_id: "ZR-1".to_string(),
            report_date: "2026-03-05".to_string(),
            generated_at: "2026-03-05T23:59:00Z".to_string(),
            shift_ref: "SHIFT-001".to_string(),
            terminal_name: "Front".to_string(),
            total_orders: 120,
            gross_sales: 980.0,
            net_sales: 880.0,
            cash_sales: 500.0,
            card_sales: 380.0,
            refunds_total: 10.0,
            voids_total: 4.0,
            discounts_total: 6.0,
            expenses_total: 15.0,
            cash_variance: -1.0,
            ..ZReportDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert_eq!(out.body_mode, EscPosBodyMode::RasterExact);
        assert!(count_sequence(&out.bytes, &[0x1D, b'v', b'0']) >= 1);
    }

    #[test]
    fn classic_kitchen_ticket_raster_exact_returns_raster_body_mode() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::KitchenTicket(KitchenTicketDoc {
            order_number: "KT-RASTER-19".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:27:00Z".to_string(),
            ..KitchenTicketDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        assert_eq!(out.body_mode, EscPosBodyMode::RasterExact);
    }

    #[test]
    fn escpos_raster_exact_chunks_tall_images_into_multiple_gs_v0_commands() {
        let cfg = LayoutConfig {
            emulation_mode: ReceiptEmulationMode::Escpos,
            paper_width: PaperWidth::Mm80,
            ..LayoutConfig::default()
        };
        let image = GrayImage::from_pixel(576, 500, Luma([255]));
        let bytes = raster_image_to_escpos_bytes(&image, &cfg);

        assert!(
            count_sequence(&bytes, &[0x1D, b'v', b'0']) >= 3,
            "expected tall ESC/POS raster to be chunked into multiple GS v 0 commands"
        );
    }

    #[test]
    fn delivery_slip_header_dedupes_branch_when_same_as_brand() {
        // Classic template shows org name in header; subtitle is deduped if same
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            organization_name: "Same Name".to_string(),
            store_subtitle: Some("Same Name".to_string()),
            footer_text: None, // exclude footer to isolate header dedup test
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::DeliverySlip(OrderReceiptDoc {
            order_number: "A-82".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        assert_eq!(count_text(&text, "Same Name"), 1);
    }

    #[test]
    fn delivery_slip_info_lines_delivery_order_starts_with_driver_dash_fallback() {
        let doc = OrderReceiptDoc {
            delivery_slip_mode: DeliverySlipMode::DeliveryOrder,
            ..OrderReceiptDoc::default()
        };
        let lines = delivery_slip_info_lines(&doc, "en");
        assert_eq!(lines.first().map(|(k, _)| k.as_str()), Some("Driver"));
        assert_eq!(lines.first().map(|(_, v)| v.as_str()), Some("-"));
        assert!(lines.iter().all(|(label, _)| label != "Driver ID"));
    }

    #[test]
    fn delivery_slip_info_lines_assign_driver_starts_with_driver_name() {
        let doc = OrderReceiptDoc {
            delivery_slip_mode: DeliverySlipMode::AssignDriver,
            driver_id: Some("DRV-42".to_string()),
            driver_name: Some("Nikos Driver".to_string()),
            customer_name: Some("Customer A".to_string()),
            ..OrderReceiptDoc::default()
        };
        let lines = delivery_slip_info_lines(&doc, "en");
        assert_eq!(lines.first().map(|(k, _)| k.as_str()), Some("Driver"));
        assert_eq!(lines.first().map(|(_, v)| v.as_str()), Some("Nikos Driver"));
        assert!(lines.iter().all(|(label, _)| label != "Driver ID"));
    }

    #[test]
    fn delivery_slip_info_lines_splits_packed_address_fields_when_missing() {
        let doc = OrderReceiptDoc {
            delivery_slip_mode: DeliverySlipMode::DeliveryOrder,
            customer_name: Some("Endrit".to_string()),
            delivery_address: Some("Xenofontos 28, Thessaloniki 546 41, Floor: 2".to_string()),
            ..OrderReceiptDoc::default()
        };
        let lines = delivery_slip_info_lines(&doc, "en");
        let address = lines
            .iter()
            .find(|(label, _)| label == "Address")
            .map(|(_, value)| value.as_str())
            .unwrap_or("-");
        let city = lines
            .iter()
            .find(|(label, _)| label == "City")
            .map(|(_, value)| value.as_str())
            .unwrap_or("-");
        let postal = lines
            .iter()
            .find(|(label, _)| label == "Postal")
            .map(|(_, value)| value.as_str())
            .unwrap_or("-");
        let floor = lines
            .iter()
            .find(|(label, _)| label == "Floor")
            .map(|(_, value)| value.as_str())
            .unwrap_or("-");

        assert_eq!(address, "Xenofontos 28");
        assert_eq!(city, "Thessaloniki");
        assert_eq!(postal, "54641");
        assert_eq!(floor, "2");
    }

    #[test]
    fn delivery_slip_escpos_assign_driver_prints_driver_name_without_driver_id() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::DeliverySlip(OrderReceiptDoc {
            order_number: "A-DEL-1".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-03-05T16:32:00Z".to_string(),
            delivery_slip_mode: DeliverySlipMode::AssignDriver,
            driver_id: Some("DRV-99".to_string()),
            driver_name: Some("Nikos Driver".to_string()),
            customer_name: Some("Customer One".to_string()),
            customer_phone: Some("2100000000".to_string()),
            delivery_address: Some("Main St 42".to_string()),
            delivery_city: Some("Athens".to_string()),
            delivery_postal_code: Some("10558".to_string()),
            delivery_floor: Some("2".to_string()),
            name_on_ringer: Some("Papadopoulos".to_string()),
            ..OrderReceiptDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        let driver_name_idx = text.find("Driver").unwrap_or(usize::MAX);
        let address_idx = text.find("Address").unwrap_or(usize::MAX);
        assert!(driver_name_idx < address_idx);
        assert!(text.contains("Nikos Driver"));
        assert!(!text.contains("Driver ID"));
        assert!(!text.contains("DRV-99"));
    }

    #[test]
    fn delivery_slip_payment_renders_amount_when_available() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::DeliverySlip(OrderReceiptDoc {
            order_number: "A-DEL-PAY".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-03-05T16:32:00Z".to_string(),
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 13.7,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 11.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        assert!(text.contains("Cash"));
        assert!(text.contains("11.20") || text.contains("11,20"));
    }

    #[test]
    fn delivery_order_receipt_payment_renders_amount_when_available() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-ORD-DEL-PAY".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-03-05T16:32:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 13.7,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 13.7,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 11.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        assert!(text.contains("Cash"));
        assert!(text.contains("11.20") || text.contains("11,20"));
    }

    #[test]
    fn pickup_order_receipt_payment_keeps_amount_rendered() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-ORD-PICKUP-PAY".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-05T16:32:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 13.7,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 13.7,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 11.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        assert!(text.contains("Cash"));
        assert!(text.contains("11.20") || text.contains("11,20"));
    }

    #[test]
    fn header_falls_back_to_organization_when_branch_missing() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            organization_name: "Org Name".to_string(),
            store_subtitle: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-82B".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        // Org Name appears in header + Classic star footer sub-footer
        assert!(count_text(&text, "Org Name") >= 1);
    }

    #[test]
    fn classic_kitchen_header_keeps_legacy_org_line_behavior() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            organization_name: "Brand Co".to_string(),
            store_subtitle: Some("Downtown Branch".to_string()),
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::KitchenTicket(KitchenTicketDoc {
            order_number: "KT-LEGACY-1".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            ..KitchenTicketDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("Brand Co"));
        assert!(text.contains("Downtown Branch"));
        assert!(text.contains("KITCHEN TICKET"));
    }

    #[test]
    fn classic_zreport_header_keeps_legacy_org_line_behavior() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            organization_name: "Brand Co".to_string(),
            store_subtitle: Some("Downtown Branch".to_string()),
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            report_date: "2026-02-24".to_string(),
            generated_at: "2026-02-24T10:00:00Z".to_string(),
            ..ZReportDoc::default()
        });
        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("Brand Co"));
        assert!(text.contains("Downtown Branch"));
        assert!(text.contains("Z REPORT"));
    }

    #[test]
    fn z_report_orders_staff_expenses_drawer_and_totals_for_reconciliation() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            report_date: "2026-07-23".to_string(),
            generated_at: "2026-07-23T23:59:00Z".to_string(),
            shift_ref: "5ed0983c-41be-49c6-a029-0fb848d1ae7f".to_string(),
            shift_count: Some(1),
            total_orders: 12,
            gross_sales: 230.0,
            net_sales: 220.0,
            cash_sales: 150.0,
            card_sales: 70.0,
            expenses_total: 18.0,
            opening_cash: 50.0,
            expected_cash: 182.0,
            closing_cash: 180.0,
            cash_variance: -2.0,
            expense_lines: vec![
                ZReportExpenseEntry {
                    reason: "Cleaning supplies".to_string(),
                    expense_type: "supplies".to_string(),
                    amount: 12.0,
                    created_at: Some("2026-07-23T12:00:00Z".to_string()),
                },
                ZReportExpenseEntry {
                    reason: "Taxi for stock".to_string(),
                    expense_type: "transport".to_string(),
                    amount: 6.0,
                    created_at: Some("2026-07-23T14:00:00Z".to_string()),
                },
            ],
            staff_payment_lines: vec![ZReportStaffPaymentEntry {
                staff_name: "Alex".to_string(),
                role: "cashier".to_string(),
                reason: "Payroll advance".to_string(),
                amount: 34.0,
                created_at: Some("2026-07-23T15:00:00Z".to_string()),
            }],
            staff_reports: vec![
                ZReportStaffEntry {
                    name: "Alex".to_string(),
                    role: "cashier".to_string(),
                    staff_payment: 34.0,
                    ..ZReportStaffEntry::default()
                },
                ZReportStaffEntry {
                    name: "Gjergji Haxhi".to_string(),
                    role: "driver".to_string(),
                    tips_received: 1.5,
                    ..ZReportStaffEntry::default()
                },
            ],
            staff_payments_total: 34.0,
            ..ZReportDoc::default()
        });

        let (preview_data_url, preview_warnings) =
            render_classic_raster_exact_preview_data_url(&doc, &cfg)
                .expect("Z-report raster preview");
        assert!(preview_warnings.is_empty());
        if let Some(path) = std::env::var_os("POS_TAURI_AUDIT_Z_REPORT_PNG") {
            let encoded = preview_data_url
                .strip_prefix("data:image/png;base64,")
                .expect("PNG data URL");
            let png = BASE64_STANDARD.decode(encoded).expect("decode preview PNG");
            std::fs::write(path, png).expect("write requested audit preview");
        }

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        let expenses = text.find("EXPENSES").expect("expense section");
        let staff = text.find("STAFF").expect("staff section");
        let drawer = text.find("CASH DRAWER").expect("drawer section");
        let money_in_drawer = text.find("Counted Cash").expect("counted drawer money");
        let totals = text.rfind("TOTAL").expect("final totals section");

        assert!(staff < expenses);
        assert!(expenses < drawer);
        assert!(drawer < money_in_drawer);
        assert!(money_in_drawer < totals);
        assert!(text.contains("Cleaning supplies"));
        assert!(text.contains("Taxi for stock"));
        assert!(text.contains("--:-- - --:--"));
        let expense_section = &text[expenses..drawer];
        assert!(expense_section.contains("STAFF PAYMENT"));
        assert!(!expense_section.contains("STAFF PAYMENTS"));
        assert!(!expense_section.contains("Staff Payment:"));
        assert!(expense_section.contains("Alex"));
        assert!(expense_section.contains("Payroll advance"));
        assert!(expense_section.contains("34.00") || expense_section.contains("34,00"));
        assert_eq!(
            expense_section.matches("34.00").count() + expense_section.matches("34,00").count(),
            1,
            "the detailed staff payment must appear once in expense analysis"
        );
        assert!(expense_section.contains("Total Expenses"));
        assert!(expense_section.contains("52.00") || expense_section.contains("52,00"));
        assert!(!text.contains("5ed0983c-41be-49c6-a029-0fb848d1ae7f"));
        assert!(text.contains("Shift"));
        let staff_section = &text[staff..expenses];
        assert!(staff_section.contains("Alex"));
        assert!(staff_section.contains("Payout"));
        assert!(staff_section.contains("34.00") || staff_section.contains("34,00"));
        assert!(staff_section.contains("Gjergji Haxhi"));
        assert!(staff_section.contains("Tips Received"));
        assert!(staff_section.contains("1.50") || staff_section.contains("1,50"));
        assert!(
            !text.contains("Staff Payouts"),
            "the aggregate staff payout must not be repeated outside expense analysis"
        );

        let html = render_html(&doc, &cfg);
        let html_staff = html.find("STAFF").expect("HTML staff section");
        let html_drawer = html.find("CASH DRAWER").expect("HTML drawer section");
        let html_expenses = html.find("EXPENSES").expect("HTML expense section");
        assert!(html_staff < html_expenses);
        assert!(html_expenses < html_drawer);
        let html_expense_section = &html[html_expenses..html_drawer];
        assert!(html_expense_section
            .contains("<div class=\"center\"><strong>STAFF PAYMENT</strong></div>"));
        assert!(!html_expense_section.contains("Staff Payment:"));
        assert!(html_expense_section.contains("Alex"));
        assert!(html_expense_section.contains("Payroll advance"));
        assert!(html_expense_section.contains("34.00"));
        assert_eq!(
            html_expense_section.matches("34.00").count(),
            1,
            "the HTML expense analysis must list each staff payment once"
        );
        assert!(html_expense_section.contains("Total Expenses"));
        assert!(html_expense_section.contains("52.00"));
        assert!(!html.contains("5ed0983c-41be-49c6-a029-0fb848d1ae7f"));
        let html_staff_section = &html[html_staff..html_expenses];
        assert!(html_staff_section.contains("Payout"));
        assert!(html_staff_section.contains("34.00"));
        assert!(html_staff_section.contains("Gjergji Haxhi"));
        assert!(html_staff_section.contains("Tips Received"));
        assert!(html_staff_section.contains("1.50"));
        assert!(!html.contains("Staff Payouts"));

        let opening = text[drawer..].find("Opening").expect("opening row");
        let cash_sales = text[drawer..]
            .find("Till Cash Sales")
            .expect("till cash sales row");
        let expected = text[drawer..].find("Expected").expect("expected row");
        let counted = text[drawer..]
            .find("Counted Cash")
            .expect("counted cash row");
        let variance = text[drawer..].find("Variance").expect("variance row");
        assert!(opening < cash_sales);
        assert!(cash_sales < expected);
        assert!(expected < counted);
        assert!(counted < variance);
    }

    #[test]
    fn z_report_staff_analysis_prints_cash_card_and_their_total() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            staff_reports: vec![ZReportStaffEntry {
                name: "Driver One".to_string(),
                role: "driver".to_string(),
                order_count: 7,
                cash_amount: 31.60,
                card_amount: 50.95,
                total_amount: 82.55,
                ..ZReportStaffEntry::default()
            }],
            ..ZReportDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        let staff_start = text.find("STAFF").expect("staff section");
        let drawer_start = text[staff_start..]
            .find("CASH DRAWER")
            .map(|offset| staff_start + offset)
            .expect("cash drawer section");
        let staff_section = &text[staff_start..drawer_start];

        assert!(staff_section.contains("Cash"));
        assert!(staff_section.contains("Card"));
        assert!(staff_section.contains("TOTAL"));
        assert!(staff_section.contains("82.55"));
    }

    fn local_hm(iso: &str) -> String {
        chrono::DateTime::parse_from_rfc3339(iso)
            .expect("parse fixture time")
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string()
    }

    #[test]
    fn shift_times_are_the_stores_local_time_never_the_stored_utc_text() {
        // field incident: the Z slip showed 16:07 for a 19:07 Greek check-in.
        let athens = Some(chrono_tz::Europe::Athens);
        let stored = "2026-10-06T16:07:12.689Z";
        assert_eq!(format_time_hm(stored, athens).as_deref(), Some("19:07"));
        // The same instant written with an offset prints the same local time.
        assert_eq!(
            format_time_hm("2026-10-06T19:07:12.689+03:00", athens).as_deref(),
            Some("19:07")
        );
        // SQLite's datetime('now') carries no offset and is UTC.
        assert_eq!(
            format_time_hm("2026-10-06 16:07:12", athens).as_deref(),
            Some("19:07")
        );
        assert_eq!(
            format_time_hm(" 2026-10-06T16:07:12Z ", athens).as_deref(),
            Some("19:07")
        );
        // A Swiss store reads the same instant an hour earlier.
        assert_eq!(
            format_time_hm(stored, Some(chrono_tz::Europe::Zurich)).as_deref(),
            Some("18:07")
        );
        assert_eq!(format_time_hm("not a time", athens), None);
        assert_eq!(format_time_hm("", athens), None);
        // Without a store zone the device's clock is used, as before.
        assert_eq!(format_time_hm(stored, None), Some(local_hm(stored)));
    }

    #[test]
    fn z_report_prints_each_shift_in_the_stores_local_time() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            footer_text: None,
            store_time_zone: Some(chrono_tz::Europe::Athens),
            ..LayoutConfig::default()
        };
        let check_in = "2026-10-06T16:07:12.689Z";
        let check_out = "2026-10-07T00:05:42.767Z";
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            staff_reports: vec![
                ZReportStaffEntry {
                    name: "Cashier One".to_string(),
                    role: "cashier".to_string(),
                    check_in: Some(check_in.to_string()),
                    check_out: Some(check_out.to_string()),
                    ..ZReportStaffEntry::default()
                },
                ZReportStaffEntry {
                    name: "Driver Open".to_string(),
                    role: "driver".to_string(),
                    check_in: Some(check_in.to_string()),
                    check_out: None,
                    ..ZReportStaffEntry::default()
                },
            ],
            ..ZReportDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();

        assert!(
            text.contains("19:07 - 03:05"),
            "missing store times in {text}"
        );
        assert!(text.contains("19:07 - --:--"), "{text}");
        assert!(
            !text.contains("16:07 - 00:05"),
            "printed the stored UTC text"
        );
    }

    #[test]
    fn z_report_drawer_uses_one_simple_complete_equation() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            footer_text: None,
            ..LayoutConfig::default()
        };
        let mut doc_value = serde_json::to_value(ZReportDoc {
            report_date: "2026-07-24".to_string(),
            generated_at: "2026-07-25T12:04:15Z".to_string(),
            cash_sales: 250.10,
            refunds_total: 0.10,
            expenses_total: 242.0,
            opening_cash: 137.64,
            expected_cash: 109.64,
            closing_cash: 131.74,
            cash_variance: 22.10,
            driver_cash_given: 40.0,
            driver_cash_returned: 119.55,
            staff_payments_total: 36.0,
            ..ZReportDoc::default()
        })
        .expect("serialize Z-report fixture");
        doc_value["drawer_cash_sales"] = serde_json::json!(170.55);
        let doc = ReceiptDocument::ZReport(
            serde_json::from_value(doc_value).expect("deserialize Z-report fixture"),
        );

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        let drawer = text.find("CASH DRAWER").expect("drawer section");
        let totals = text.rfind("TOTAL").expect("daily totals");
        let drawer_section = &text[drawer..totals];

        assert!(drawer_section.contains("Opening"));
        assert!(drawer_section.contains("Till Cash Sales"));
        assert!(drawer_section.contains("170.55"));
        assert!(drawer_section.contains("Net Driver Cash"));
        assert!(drawer_section.contains("+79.55"));
        assert!(drawer_section.contains("All Cash Out"));
        assert!(drawer_section.contains("-278.10"));
        assert!(drawer_section.contains("Expected"));
        assert!(drawer_section.contains("109.64"));
        assert!(drawer_section.contains("Counted Cash"));
        assert!(drawer_section.contains("131.74"));
        assert!(drawer_section.contains("Variance"));
        assert!(drawer_section.contains("22.10"));
    }

    #[test]
    fn receipt_label_translates_shift_and_zreport_terms() {
        assert_eq!(receipt_label("el", "SHIFT CHECKOUT"), "ΚΛΕΙΣΙΜΟ ΒΑΡΔΙΑΣ");
        assert_eq!(receipt_label("el", "Z REPORT"), "ΑΝΑΦΟΡΑ Z");
        assert_eq!(receipt_label("el", "Driver ID"), "ID Οδηγού");
        assert_eq!(receipt_label("el", "Expense"), "Έξοδο");
        assert_eq!(receipt_label("el", "EXPENSES"), "ΕΞΟΔΑ");
        assert_eq!(receipt_label("el", "Staff Payment"), "Πληρωμή Προσωπικού");
        assert_eq!(receipt_label("el", "Staff Payments"), "Πληρωμές Προσωπικού");
        assert_eq!(receipt_label("el", "Drawer"), "Ταμείο");
        assert_eq!(receipt_label("de", "Staff Payment"), "Mitarbeiterzahlung");
        assert_eq!(
            receipt_label("fr", "Staff Payment"),
            "Paiement du personnel"
        );
        assert_eq!(receipt_label("it", "Staff Payment"), "Pagamento personale");
        assert_eq!(receipt_label("fr", "Orders"), "Commandes");
        assert_eq!(receipt_label("fr", "Expense"), "Depense");
        assert_eq!(receipt_label("de", "Generated"), "Erstellt");
        assert_eq!(receipt_label("de", "Expense"), "Ausgabe");
        assert_eq!(receipt_label("it", "Variance"), "Differenza");
        assert_eq!(receipt_label("it", "Expense"), "Spesa");
    }

    #[test]
    fn receipt_label_covers_albanian() {
        assert_eq!(receipt_label("sq", "SHIFT CHECKOUT"), "MBYLLJE TURNI");
        assert_eq!(receipt_label("sq", "Z REPORT"), "RAPORTI Z");
        assert_eq!(receipt_label("sq", "Tip"), "Bakshish");
        assert_eq!(receipt_label("sq", "Change"), "Kusuri");
        assert_eq!(receipt_label("sq", "Cash"), "Kesh");
        assert_eq!(receipt_label("sq", "Without"), "Pa");
        assert_eq!(receipt_label("sq", "Little"), "Pak");
        assert_eq!(translate_order_type("sq", "dine-in"), "NË LOKAL");
        assert_eq!(translate_order_type("sq", "delivery"), "DËRGESË");
        // An unknown key still falls back to the key itself, never to blank.
        assert_eq!(receipt_label("sq", "Not A Real Label"), "Not A Real Label");
    }

    #[test]
    fn receipt_label_refund_keeps_one_translation_per_language() {
        // Each table once carried a second, unreachable "Refund" arm in its
        // Z-report block; only the first arm ever printed.
        assert_eq!(receipt_label("el", "Refund"), "Επιστροφή");
        assert_eq!(receipt_label("de", "Refund"), "Erstattung");
        assert_eq!(receipt_label("fr", "Refund"), "Remboursement");
        assert_eq!(receipt_label("it", "Refund"), "Rimborso");
        assert_eq!(receipt_label("sq", "Refund"), "Rimbursim");
        assert_eq!(receipt_label("en", "Refund"), "Refund");
    }

    #[test]
    fn albanian_keeps_greek_content_printable_on_the_auto_code_page() {
        // Albanian labels fold to ASCII on the text path, so the auto code page
        // stays Greek: product names typed in Greek must not turn into `?`.
        assert_eq!(language_to_character_set("sq"), "PC737_GREEK");
        assert_eq!(language_to_character_set("SQ "), "PC737_GREEK");
    }

    #[test]
    fn z_report_shift_line_never_exposes_internal_uuid() {
        let raw_uuid = "5ed0983c-41be-49c6-a029-0fb848d1ae7f";
        let single_shift = ZReportDoc {
            shift_ref: raw_uuid.to_string(),
            shift_count: Some(1),
            ..ZReportDoc::default()
        };
        assert_eq!(
            z_report_shift_line(&single_shift, "en"),
            Some(("Shift".to_string(), "1".to_string()))
        );

        let prefixed_uuid = ZReportDoc {
            shift_ref: format!("shift-{raw_uuid}"),
            shift_count: None,
            ..ZReportDoc::default()
        };
        assert_eq!(z_report_shift_line(&prefixed_uuid, "en"), None);

        let readable_shift = ZReportDoc {
            shift_ref: "SHIFT-001".to_string(),
            shift_count: Some(1),
            ..ZReportDoc::default()
        };
        assert_eq!(
            z_report_shift_line(&readable_shift, "en"),
            Some(("Shift".to_string(), "SHIFT-001".to_string()))
        );
    }

    #[test]
    fn z_report_expense_total_does_not_use_grand_total_typography() {
        let preset = raster_exact_preset_for_paper(PaperWidth::Mm80);
        let expense_total = z_report_expense_total_style(&preset);

        assert_eq!(expense_total.size_px, preset.section_style.size_px);
        assert!(
            expense_total.size_px < preset.total_style.size_px,
            "expense subtotal must not be as large as the Drawer row or the final report total",
        );
    }

    #[test]
    fn z_report_localizes_an_expense_without_a_saved_reason() {
        let cfg = LayoutConfig {
            language: "el".to_string(),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ZReport(ZReportDoc {
            expenses_total: 5.0,
            expense_lines: vec![ZReportExpenseEntry {
                reason: String::new(),
                amount: 5.0,
                ..ZReportExpenseEntry::default()
            }],
            ..ZReportDoc::default()
        });

        let html = render_html(&doc, &cfg);
        assert!(html.contains("Έξοδο"));
        assert!(!html.contains(">Expense<"));
    }

    #[test]
    fn classic_text_non_customer_receipts_use_configured_language_labels() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "it".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            footer_text: None,
            ..LayoutConfig::default()
        };

        let shift = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-001".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Staff".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let shift_text = String::from_utf8_lossy(&render_escpos(&shift, &cfg).bytes).to_string();
        assert!(shift_text.contains(receipt_label("it", "SHIFT CHECKOUT")));
        assert!(shift_text.contains(receipt_label("it", "Orders")));
        assert!(shift_text.contains(receipt_label("it", "Role")));
        assert!(shift_text.contains(&receipt_role_text("it", "cashier")));
        assert!(!shift_text.contains("SHIFT-001"));

        let z_report = ReceiptDocument::ZReport(ZReportDoc {
            report_id: "ZR-1".to_string(),
            report_date: "2026-03-05".to_string(),
            generated_at: "2026-03-05T23:59:00Z".to_string(),
            shift_ref: String::new(),
            shift_count: Some(3),
            terminal_name: "Front".to_string(),
            total_orders: 120,
            gross_sales: 980.0,
            net_sales: 880.0,
            cash_sales: 500.0,
            card_sales: 380.0,
            refunds_total: 10.0,
            voids_total: 4.0,
            discounts_total: 6.0,
            expenses_total: 15.0,
            cash_variance: -1.0,
            ..ZReportDoc::default()
        });
        let z_text = String::from_utf8_lossy(&render_escpos(&z_report, &cfg).bytes).to_string();
        assert!(z_text.contains(receipt_label("it", "Z REPORT")));
        assert!(z_text.contains(receipt_label("it", "Generated")));
        assert!(z_text.contains(receipt_label("it", "Shifts")));
        assert!(z_text.contains("3"));
        assert!(z_text.contains("Front"));
        assert!(!z_text.contains("snapshot"));
    }

    #[test]
    fn classic_text_driver_shift_checkout_renders_summary_without_delivery_rows() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            store_time_zone: Some(chrono_tz::America::New_York),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(sample_driver_shift_checkout_doc());
        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();

        assert!(text.contains("Check-out"));
        // 16:00 UTC on 05/03/2026 is 11:00 in New York (EST, before DST).
        assert!(text.contains("05/03/2026 11:00"), "{text}");
        assert!(!text.contains("05/03/2026 16:00"), "{text}");
        assert!(text.contains("Starting Amount"));
        assert!(text.contains("4 DELIVERIES"));
        assert!(text.contains("Tips kept"));
        assert!(text.contains("Canceled/Refunded: 1"));
        assert!(text.contains("30.50") || text.contains("30,50"));
        assert!(text.contains("40.00") || text.contains("40,00"));
        assert!(text.contains("Actual Returned"));
        assert!(text.contains("38.00") || text.contains("38,00"));
        assert!(text.contains("Variance"));
        assert!(text.contains("-2.00") || text.contains("-2,00"));
        assert!(!text.contains("DRIVER SUMMARY"));
        assert!(!text.contains("Expected"));
        assert!(!text.contains("Closing"));
        assert!(!text.contains("42.50"));
        // The line that adds the deliveries up, and no list of them.
        assert_eq!(text.matches("DELIVERIES").count(), 1, "{text}");
    }

    #[test]
    fn fix_win6_closed_driver_checkout_prints_stored_variance() {
        let doc = ShiftCheckoutDoc {
            amount_to_return: 51.60,
            closing_amount: Some(51.60),
            variance_amount: Some(7.20),
            ..sample_driver_shift_checkout_doc()
        };

        let variance = driver_slip_rows(&doc)
            .into_iter()
            .find(|row| row.label_key == "Variance")
            .expect("driver variance row")
            .amount;

        assert_eq!(variance, 7.20);
    }

    #[test]
    fn box_slip_driver_number_is_visible_on_both_renderers() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let mut checkout = sample_driver_shift_checkout_doc();
        checkout.driver_deliveries.push(DriverDeliveryLine {
            order_number: "#TEST-123".into(),
            box_order_label: Some("#TEST-123".into()),
            delivery_address: Some("Test 19".into()),
            total_amount: 15.7,
            payment_method: "cash".into(),
            cash_collected: 15.7,
            delivery_fee: 0.0,
            tip_amount: 0.0,
            status: "completed".into(),
        });
        let doc = ReceiptDocument::ShiftCheckout(checkout);
        assert!(render_html(&doc, &cfg).contains("#TEST-123"));
        assert!(String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).contains("#TEST-123"));
    }

    #[test]
    fn driver_checkout_delivery_rows_show_day_number_address_amount_and_payment_marker() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let deliveries: Vec<DriverDeliveryLine> = serde_json::from_value(serde_json::json!([
            {
                "order_number": "ORD-20260725-00005",
                "delivery_address": "Αλεξανδρείας 24",
                "total_amount": 5.60,
                "payment_method": "card",
                "cash_collected": 0.0,
                "delivery_fee": 0.0,
                "tip_amount": 0.0,
                "status": "completed"
            }
        ]))
        .expect("driver delivery fixture");
        assert_eq!(driver_delivery_label(&deliveries[0]), "005 Αλεξανδρείας 24");
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            driver_deliveries: deliveries,
            ..sample_driver_shift_checkout_doc()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        let html = render_html(&doc, &cfg);
        assert!(html.contains("Αλεξανδρείας 24"));
        for rendered in [&text, &html] {
            assert!(rendered.contains("005"));
            assert!(rendered.contains("5.60"));
            assert!(!rendered.contains("ORD-20260725-00005"));
        }
        assert!(text.contains("[Card]"));
        assert!(html.contains("data-payment-icon=\"card\""));
        assert!(!html.contains("[Card]"));
    }

    /// The driver of 20/12/2026: two deliveries in cash, one by card and nine
    /// the customers had paid BOX online.
    fn driver_slip_with_orders_paid_online() -> ShiftCheckoutDoc {
        let delivery = |label: &str, address: &str, total: f64, method: &str| DriverDeliveryLine {
            order_number: label.to_string(),
            box_order_label: label.starts_with('#').then(|| label.to_string()),
            delivery_address: Some(address.to_string()),
            total_amount: total,
            payment_method: method.to_string(),
            cash_collected: if method == "cash" { total } else { 0.0 },
            status: "delivered".to_string(),
            ..DriverDeliveryLine::default()
        };
        let mut collections = driver_collections(12, &[("card", 1, 660), ("cash", 2, 1610)]);
        collections.add("card", 9, 10400, 10400);
        ShiftCheckoutDoc {
            shift_id: "evening".to_string(),
            role_type: "driver".to_string(),
            staff_name: "Οδηγός".to_string(),
            terminal_name: "Ταμείο".to_string(),
            check_in: "2026-12-19T22:27:00Z".to_string(),
            check_out: "2026-12-20T05:05:00Z".to_string(),
            opening_amount: 20.0,
            driver_collections: collections,
            amount_to_return: 36.1,
            closing_amount: Some(36.1),
            variance_amount: Some(0.0),
            driver_deliveries: vec![
                delivery("068", "Οδός Α 37", 6.6, "card"),
                delivery("040", "Οδός Β 104", 10.0, "cash"),
                delivery("061", "Οδός Γ 118", 6.1, "cash"),
                delivery("#B478", "Οδός Δ 13", 11.5, "online"),
                delivery("#B477", "Οδός Ε 52", 12.4, "online"),
                delivery("#B476", "Οδός Ζ 5", 9.8, "online"),
                delivery("#B475", "Οδός Η 27", 14.3, "online"),
                delivery("#B474", "Οδός Θ 24", 10.0, "online"),
                delivery("#B473", "Οδός Ι 27", 13.2, "online"),
                delivery("#B472", "Οδός Κ 47", 8.7, "online"),
                delivery("#B471", "Οδός Λ 52", 12.1, "online"),
                delivery("#B470", "Οδός Μ 8", 12.0, "online"),
            ],
            ..ShiftCheckoutDoc::default()
        }
    }

    /// Founder, 20/12/2026 (a live shop): this driver's slip had cash
    /// twice and card twice, and the two calculations did not agree. Each
    /// amount prints once and every card is in one line («όλα τα κάρτα σε ένα,
    /// δε χρειάζεται να διαχωρίζει και πλατφόρμα»); their part of the Z prints
    /// the same lines. It replaces the separate «Κάρτα online» line of
    /// 23/11/2026.
    #[test]
    fn a_driver_slip_and_their_z_entry_print_each_amount_once_with_every_card_in_one_line() {
        let doc = driver_slip_with_orders_paid_online();
        let expected = [
            ("strong", "12 ΠΑΡΑΔΟΣΕΙΣ", "126,70"),
            ("span", "Κάρτα: 10", "110,60"),
            ("span", "Μετρητά: 2", "16,10"),
            ("span", "Αρχικό Ποσό", "20,00"),
            ("strong", "Επιστροφή", "36,10"),
            ("span", "Πραγματική Επιστροφή", "36,10"),
            ("span", "Διαφορά", "0,00"),
        ]
        .map(|(tag, label, amount)| {
            format!("<div class=\"line\"><{tag}>{label}</{tag}><{tag}>{amount}</{tag}></div>")
        })
        .concat();
        let z = ReceiptDocument::ZReport(ZReportDoc {
            delivery_module_enabled: Some(true),
            staff_reports: vec![ZReportStaffEntry {
                name: "Οδηγός".to_string(),
                role: "driver".to_string(),
                // What a Z without the driver's checkout prints from.
                order_count: 12,
                cash_amount: 16.1,
                card_amount: 6.6,
                total_amount: 126.7,
                opening_cash: 20.0,
                driver_checkout: Some(shift_checkout_driver_figures(&doc)),
                ..ZReportStaffEntry::default()
            }],
            ..ZReportDoc::default()
        });
        let slip = ReceiptDocument::ShiftCheckout(doc);
        let greek = slip_cfg("el", "€");
        let slip_html = render_html(&slip, &greek);
        assert!(slip_html.contains(&expected), "{slip_html}");
        let z_html = render_html(&z, &greek);
        assert!(z_html.contains(&expected), "{z_html}");
        // The driver's entry has nothing but their name and these lines.
        let entry = z_html.split("<strong>Οδηγός (").nth(1).unwrap();
        let (_, lines) = entry.split_once("</strong></div>").unwrap();
        assert!(lines.starts_with(&format!("{expected}</div>")), "{entry}");

        // The plain-text bytes are in the printer's code page: read in English.
        for output in [
            escpos_text(&slip, &slip_cfg("en", "€")),
            escpos_text(&z, &slip_cfg("en", "€")),
        ] {
            let mut at = 0;
            for (label, amount) in [
                ("12 DELIVERIES", "126.70"),
                ("Card: 10", "110.60"),
                ("Cash: 2", "16.10"),
                ("Starting Amount", "20.00"),
                ("Return", "36.10"),
                ("Actual Returned", "36.10"),
                ("Variance", "0.00"),
            ] {
                let found = output[at..]
                    .find(label)
                    .unwrap_or_else(|| panic!("no {label:?} after {at} in:\n{output}"));
                at += found;
                let line = output[at..].lines().next().unwrap();
                assert!(line.contains(amount), "{label}: {line:?}");
            }
            // Nothing the two old calculations printed.
            for old in ["16.60", "22.70", "104.00", "Net collections", "Total Sells"] {
                assert!(!output.contains(old), "{old:?} in:\n{output}");
            }
        }
    }

    /// The rows a driver's checkout adds only when they carry money, in the
    /// order of the calculation, and the words of each language.
    #[test]
    fn a_driver_slip_explains_expenses_tips_cancellations_and_a_payout() {
        let mut collections =
            driver_collections(1, &[("cash", 1, 800), ("twint", 1, 450), ("other", 1, 300)]);
        collections.add_cancelled(2, 1150);
        let mut doc = ShiftCheckoutDoc {
            role_type: "driver".to_string(),
            opening_amount: 20.0,
            driver_collections: collections,
            total_expenses: 3.5,
            tips_received: 2.0,
            amount_to_return: 22.5,
            closing_amount: Some(22.0),
            variance_amount: Some(-0.5),
            ..ShiftCheckoutDoc::default()
        };
        let printed = |doc: &ShiftCheckoutDoc, language: &str| -> Vec<(String, String)> {
            driver_slip_rows(doc)
                .iter()
                .map(|row| (row.label(language), row.format(money)))
                .collect()
        };
        let expected = |rows: &[(&str, &str)]| -> Vec<(String, String)> {
            rows.iter()
                .map(|(label, amount)| (label.to_string(), amount.to_string()))
                .collect()
        };
        assert_eq!(
            printed(&doc, "en"),
            expected(&[
                ("1 DELIVERY", "15.50"),
                ("Cash: 1", "8.00"),
                ("TWINT: 1", "4.50"),
                ("Other: 1", "3.00"),
                ("Canceled/Refunded: 2", "11.50"),
                ("Starting Amount", "20.00"),
                ("Expenses", "-3.50"),
                ("Tips kept", "-2.00"),
                ("Return", "22.50"),
                ("Actual Returned", "22.00"),
                ("Variance", "-0.50"),
            ])
        );
        for (language, one, many) in [
            ("el", "1 ΠΑΡΑΔΟΣΗ", "3 ΠΑΡΑΔΟΣΕΙΣ"),
            ("en", "1 DELIVERY", "3 DELIVERIES"),
            ("de", "1 LIEFERUNG", "3 LIEFERUNGEN"),
            ("fr", "1 LIVRAISON", "3 LIVRAISONS"),
            ("it", "1 CONSEGNA", "3 CONSEGNE"),
            ("sq", "1 DËRGESË", "3 DËRGESA"),
        ] {
            assert_eq!(printed(&doc, language)[0].0, one);
            let three = ShiftCheckoutDoc {
                driver_collections: driver_collections(3, &[]),
                ..doc.clone()
            };
            assert_eq!(printed(&three, language)[0].0, many);
        }

        // Money the drawer owes the driver stands in place of the return, and
        // nothing was handed over.
        doc.driver_drawer_payout = Some(4.0);
        let rows = printed(&doc, "el");
        assert!(rows.contains(&("Πληρωμή από το συρτάρι:".to_string(), "4.00".to_string())));
        for absent in ["Επιστροφή", "Πραγματική Επιστροφή"] {
            assert!(rows.iter().all(|(label, _)| label != absent), "{rows:?}");
        }
    }

    /// The screen, Android and the exports take these lines from
    /// `shared/reports/driver-checkout.ts`, pinned by the same vectors.
    #[test]
    fn a_driver_checkout_has_the_lines_of_the_shared_vectors() {
        let vectors = crate::driver_collections::shared_vectors();
        for vector in vectors["checkouts"].as_array().unwrap() {
            let money = |key: &str| vector[key].as_i64().map(|cents| cents as f64 / 100.0);
            let block = vector["block"].as_u64().unwrap() as usize;
            let rows = driver_checkout_rows(&DriverCheckoutFigures {
                collections: crate::driver_collections::shared_vector_block(&vectors, block),
                opening_amount: money("openingCents").unwrap(),
                total_expenses: money("expensesCents").unwrap(),
                kept_tips: money("keptTipsCents").unwrap(),
                amount_to_return: money("returnCents").unwrap(),
                drawer_payout: money("payoutCents"),
                actual_returned: money("actualReturnedCents"),
                variance: money("varianceCents"),
            });
            let lines = rows
                .iter()
                .map(|row| {
                    let key = match row.label_key {
                        "DELIVERIES" => "deliveries",
                        "Card" => "card",
                        "Cash" => "cash",
                        "TWINT" => "twint",
                        "Other" => "other",
                        "Canceled/Refunded" => "cancelled",
                        "Starting Amount" => "opening",
                        "Expenses" => "expenses",
                        "Tips kept" => "keptTips",
                        "Return" => "return",
                        "Drawer payout" => "payout",
                        "Actual Returned" => "actualReturned",
                        "Variance" => "variance",
                        unknown => unknown,
                    };
                    let strength = match row.strength {
                        RowStrength::Plain => "plain",
                        RowStrength::Strong => "strong",
                        RowStrength::Total => "total",
                    };
                    let cents = (row.amount * 100.0).round() as i64;
                    serde_json::json!([key, row.orders, cents, strength])
                })
                .collect::<Vec<_>>();
            assert_eq!(
                serde_json::Value::from(lines),
                vector["lines"],
                "{}",
                vector["name"]
            );
        }
    }

    /// The slip stores print is the raster one. Each delivery paid online
    /// keeps the card mark, and every payment method takes one row.
    /// Set DRIVER_CHECKOUT_PREVIEW_PNG to a path to keep the picture.
    #[test]
    fn the_printed_driver_checkout_draws_one_row_per_payment_method() {
        // The mark: a card, never the banknote, and never both.
        assert_eq!(driver_payment_icons("online"), &[DriverPaymentIcon::Card]);
        assert_eq!(driver_payment_icons("cash"), &[DriverPaymentIcon::Cash]);
        assert_eq!(driver_payment_marker("el", "online"), "[Κάρτα]");
        assert_eq!(driver_payment_marker("en", "online"), "[Card]");
        assert_eq!(driver_payment_marker("el", "card"), "[Κάρτα]");

        let evening = driver_slip_with_orders_paid_online();
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            language: "el".to_string(),
            currency_symbol: "€".to_string(),
            decimal_comma: true,
            store_time_zone: Some(chrono_tz::Europe::Athens),
            ..LayoutConfig::default()
        };
        let html = render_html(&ReceiptDocument::ShiftCheckout(evening.clone()), &cfg);
        assert_eq!(html.matches("data-payment-icon=\"card\"").count(), 10);
        assert_eq!(html.matches("data-payment-icon=\"cash\"").count(), 2);

        let draw = |doc: ShiftCheckoutDoc| {
            let document = ReceiptDocument::ShiftCheckout(doc);
            assert_eq!(
                render_escpos(&document, &cfg).body_mode,
                EscPosBodyMode::RasterExact
            );
            render_classic_non_customer_raster_exact_ttf(&document, &cfg)
                .expect("draw the driver checkout")
        };
        let slip = draw(evening.clone());
        let mut more_methods = evening.clone();
        more_methods.driver_collections.add("twint", 1, 450, 0);
        let one_row = draw(more_methods).height() - slip.height();
        assert!(
            (20..=80).contains(&one_row),
            "a payment method adds {one_row} px"
        );
        // Marking a delivery differently changes the picture, never its size:
        // the card mark stands where the banknote stood.
        let all_cash = draw(ShiftCheckoutDoc {
            driver_deliveries: evening
                .driver_deliveries
                .iter()
                .cloned()
                .map(|line| DriverDeliveryLine {
                    payment_method: "cash".to_string(),
                    ..line
                })
                .collect(),
            ..evening.clone()
        });
        assert_eq!(all_cash.dimensions(), slip.dimensions());
        assert_ne!(all_cash.as_raw(), slip.as_raw());

        if let Ok(path) = std::env::var("DRIVER_CHECKOUT_PREVIEW_PNG") {
            slip.save(&path).expect("keep the picture");
        }
    }

    /// Founder, 23/11/2026: «το row του νομίσματος δε χρειάζεται». The slip
    /// stores print (the raster one) has no currency row on a shift checkout:
    /// each of its amounts carries its own sign. The plain-text and HTML
    /// renderings print bare numbers, so they keep the row as their one unit.
    #[test]
    fn the_printed_shift_checkout_has_no_currency_row() {
        // The raster slip draws pixels, so its rows are pinned by the source.
        let source = include_str!("receipt_renderer.rs");
        let banner = "canvas.draw_reverse_banner(receipt_label(lang, \"SHIFT CHECKOUT\"));";
        assert_eq!(source.matches(banner).count(), 1);
        let arm = &source[source.find(banner).unwrap()..];
        let arm = &arm[..arm.find("ReceiptDocument::ZReport(doc) => {").unwrap()];
        let header = &arm[..arm.find("receipt_label(lang, \"Check-in\")").unwrap()];
        assert!(header.contains("receipt_label(lang, \"Staff\")"));
        assert!(header.contains("receipt_label(lang, \"Terminal\")"));
        assert!(!arm.contains("receipt_label(lang, \"Currency\")"));
        // What makes the row unnecessary there: no amount is a bare number.
        assert!(arm.matches("money_with_currency_locale(").count() >= 10);
        assert!(!arm.contains("money_locale("));

        // Where amounts are bare numbers the row still names their unit.
        let cfg = |language: &str| LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: language.to_string(),
            currency_symbol: "€".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let document = ReceiptDocument::ShiftCheckout(sample_driver_shift_checkout_doc());
        // The plain-text bytes are in the printer's code page: read in English.
        let text = String::from_utf8_lossy(&render_escpos(&document, &cfg("en")).bytes).to_string();
        assert!(text.contains("Currency"), "{text}");
        assert!(render_html(&document, &cfg("el")).contains("<span>Νόμισμα</span>"));
    }

    #[test]
    fn driver_checkout_raster_uses_compact_order_grid_payment_icon() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            driver_deliveries: vec![DriverDeliveryLine {
                order_number: "005".to_string(),
                delivery_address: Some("Alexandrias 24".to_string()),
                total_amount: 5.60,
                payment_method: "card".to_string(),
                status: "completed".to_string(),
                ..DriverDeliveryLine::default()
            }],
            ..sample_driver_shift_checkout_doc()
        });

        let image =
            render_classic_non_customer_raster_exact_ttf(&doc, &cfg).expect("render checkout");
        let scan_left = image.width().saturating_sub(40);
        let scan_top = image.height().saturating_sub(70);
        let mut longest_horizontal_stroke = 0_u32;
        for y in scan_top..image.height() {
            let mut current_stroke = 0_u32;
            for x in scan_left..image.width() {
                if image.get_pixel(x, y).0[0] < 96 {
                    current_stroke += 1;
                    longest_horizontal_stroke = longest_horizontal_stroke.max(current_stroke);
                } else {
                    current_stroke = 0;
                }
            }
        }

        assert!(
            longest_horizontal_stroke >= 18,
            "expected the Lucide card icon's horizontal stripe, got a {longest_horizontal_stroke}px run"
        );
    }

    #[test]
    fn classic_text_cashier_shift_checkout_renders_transferred_staff_returns() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-CASHIER-002".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Cashier Two".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            transferred_staff_count: 2,
            transferred_staff_returns: 63.5,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();

        assert!(text.contains("Transferred Staff"));
        assert!(text.contains("63.50") || text.contains("63,50"));
    }

    #[test]
    fn financial_staff_checkout_receipts_show_tips_separately() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };

        for role in ["cashier", "server"] {
            let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
                shift_id: format!("SHIFT-{role}-TIPS"),
                role_type: role.to_string(),
                staff_name: "Tip Recipient".to_string(),
                check_in: "2026-07-24T08:00:00Z".to_string(),
                check_out: "2026-07-24T16:00:00Z".to_string(),
                expected_amount: Some(75.0),
                closing_amount: Some(75.0),
                tips_received: 6.5,
                ..ShiftCheckoutDoc::default()
            });

            let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
            let html = render_html(&doc, &cfg);
            assert!(
                text.contains("Tips Received"),
                "{role} text checkout must label tips"
            );
            assert!(
                text.contains("6.50") || text.contains("6,50"),
                "{role} text checkout must show the tip amount"
            );
            assert!(
                html.contains("Tips Received") && html.contains("6.50"),
                "{role} HTML checkout must show tips"
            );
        }
    }

    #[test]
    fn driver_checkout_shows_tips_as_a_subtraction_from_return() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-DRIVER-TIP-SUBTRACTION".to_string(),
            role_type: "driver".to_string(),
            staff_name: "Driver Tip".to_string(),
            check_in: "2026-07-24T08:00:00Z".to_string(),
            check_out: "2026-07-24T16:00:00Z".to_string(),
            tips_received: 6.5,
            amount_to_return: 43.5,
            ..ShiftCheckoutDoc::default()
        });

        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();
        let html = render_html(&doc, &cfg);
        assert!(text.contains("Tips kept"));
        assert!(text.contains("-6.50") || text.contains("-6,50"));
        assert!(html.contains("<span>Tips kept</span><span>-6.50</span>"));
    }

    #[test]
    fn html_driver_shift_checkout_renders_check_times_and_summary_without_delivery_rows() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            store_time_zone: Some(chrono_tz::Europe::Zurich),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(sample_driver_shift_checkout_doc());
        let html = render_html(&doc, &cfg);

        assert!(html.contains("Check-in"));
        assert!(html.contains("Check-out"));
        // 08:00 and 16:00 UTC are 09:00 and 17:00 in Zurich (CET).
        assert!(html.contains("05/03/2026 09:00"), "{html}");
        assert!(html.contains("05/03/2026 17:00"), "{html}");
        assert!(html.contains("Starting Amount"));
        assert!(html.contains("<strong>4 DELIVERIES</strong><strong>30.50</strong>"));
        assert!(html.contains(">Return<"));
        assert!(!html.contains("Amount to be Returned"));
        assert!(html.contains("Canceled/Refunded"));
        assert!(html.contains("30.50"));
        assert!(html.contains("Actual Returned"));
        assert!(html.contains("38.00"));
        assert!(html.contains("Variance"));
        assert!(html.contains("-2.00"));
        assert!(!html.contains("DRIVER SUMMARY"));
        assert!(!html.contains("Expected"));
        assert!(!html.contains("Closing"));
        assert!(!html.contains("42.50"));
        assert!(!html.contains("DRIVER DELIVERIES"));

        let greek_html = render_html(
            &doc,
            &LayoutConfig {
                template: ReceiptTemplate::Classic,
                language: "el".to_string(),
                ..LayoutConfig::default()
            },
        );
        assert!(greek_html.contains(">Επιστροφή<"));
        assert!(!greek_html.contains("Ποσό προς Επιστροφή"));
    }

    #[test]
    fn html_cashier_shift_checkout_renders_transferred_staff_returns() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            ..LayoutConfig::default()
        };
        let html = render_html(
            &ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
                shift_id: "SHIFT-CASHIER-003".to_string(),
                role_type: "cashier".to_string(),
                staff_name: "Cashier Three".to_string(),
                terminal_name: "Front Counter".to_string(),
                check_in: "2026-03-05T08:00:00Z".to_string(),
                check_out: "2026-03-05T16:00:00Z".to_string(),
                orders_count: 12,
                sales_amount: 120.5,
                total_expenses: 8.0,
                cash_refunds: 1.5,
                opening_amount: 50.0,
                cash_sales: 80.0,
                card_sales: 40.5,
                cash_drops: 5.0,
                driver_cash_given: 20.0,
                staff_payouts_total: 34.0,
                staff_payout_lines: vec![StaffPayoutLine {
                    staff_name: "Driver One".to_string(),
                    role_type: "driver".to_string(),
                    amount: 34.0,
                }],
                transferred_staff_count: 1,
                transferred_staff_returns: 60.0,
                expected_amount: Some(161.0),
                closing_amount: Some(160.0),
                variance_amount: Some(-1.0),
                ..ShiftCheckoutDoc::default()
            }),
            &cfg,
        );

        assert!(html.contains("Transferred Staff"));
        assert!(html.contains("Transferred Staff Returns"));
        assert!(html.contains("Cash Sales"));
        assert!(html.contains("Card Sales"));
        assert!(html.contains("Staff Payouts"));
        assert!(html.contains("Counted Cash"));
        assert!(html.contains("Driver One"));
        assert!(html.contains("Expected In Drawer"));
        assert!(html.contains("60.00"));
    }

    #[test]
    fn html_non_financial_shift_checkout_renders_minimal_fields_only() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            ..LayoutConfig::default()
        };
        let html = render_html(
            &ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
                shift_id: "SHIFT-KITCHEN-001".to_string(),
                role_type: "kitchen".to_string(),
                staff_name: "Kitchen Staff".to_string(),
                terminal_name: "Front Counter".to_string(),
                check_in: "2026-03-05T08:00:00Z".to_string(),
                check_out: "2026-03-05T16:00:00Z".to_string(),
                orders_count: 12,
                sales_amount: 120.5,
                total_expenses: 8.0,
                cash_refunds: 1.5,
                opening_amount: 50.0,
                expected_amount: Some(161.0),
                closing_amount: Some(160.0),
                variance_amount: Some(-1.0),
                ..ShiftCheckoutDoc::default()
            }),
            &cfg,
        );

        assert!(html.contains("Kitchen"));
        assert!(html.contains("Check-in"));
        assert!(html.contains("Check-out"));
        assert!(!html.contains("Terminal"));
        assert!(!html.contains("Orders"));
        assert!(!html.contains("Sales"));
        assert!(!html.contains("Expenses"));
        assert!(!html.contains("Expected"));
    }

    #[test]
    fn text_non_financial_shift_checkout_renders_minimal_fields_only() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-KITCHEN-002".to_string(),
            role_type: "kitchen".to_string(),
            staff_name: "Kitchen Staff".to_string(),
            terminal_name: "Front Counter".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();

        assert!(text.contains("SHIFT CHECKOUT"));
        assert!(text.contains("Kitchen"));
        assert!(text.contains("Check-in"));
        assert!(text.contains("Check-out"));
        assert!(!text.contains("Terminal"));
        assert!(!text.contains("Orders"));
        assert!(!text.contains("Sales"));
        assert!(!text.contains("Expenses"));
        assert!(!text.contains("Expected"));
    }

    #[test]
    fn classic_cashier_shift_checkout_raster_exact_expands_for_expense_lines() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let base_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-CASHIER-EXPENSES".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Cashier One".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            total_expenses: 11.0,
            expected_amount: Some(139.0),
            closing_amount: Some(139.0),
            variance_amount: Some(0.0),
            ..ShiftCheckoutDoc::default()
        });
        let expense_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            expense_lines: vec![
                ZReportExpenseEntry {
                    reason: "Fuel for delivery scooter".to_string(),
                    amount: 7.20,
                    ..ZReportExpenseEntry::default()
                },
                ZReportExpenseEntry {
                    reason: "Cleaning supplies".to_string(),
                    amount: 3.80,
                    ..ZReportExpenseEntry::default()
                },
            ],
            ..match &base_doc {
                ReceiptDocument::ShiftCheckout(doc) => doc.clone(),
                _ => unreachable!(),
            }
        });

        let base_image = render_classic_non_customer_raster_exact_ttf(&base_doc, &cfg)
            .expect("render cashier checkout without expense detail");
        let expense_image = render_classic_non_customer_raster_exact_ttf(&expense_doc, &cfg)
            .expect("render cashier checkout with expense detail");

        assert!(
            expense_image.height() > base_image.height(),
            "cashier raster receipt should grow when expense detail is rendered"
        );
    }

    #[test]
    fn classic_shift_checkout_raster_exact_expands_for_transferred_staff_audit_lines() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let base_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-CASHIER-BASE".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Cashier Base".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let transfer_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            transferred_staff_count: 2,
            transferred_staff_returns: 63.5,
            ..match &base_doc {
                ReceiptDocument::ShiftCheckout(doc) => doc.clone(),
                _ => unreachable!(),
            }
        });

        let base_image = render_classic_non_customer_raster_exact_ttf(&base_doc, &cfg)
            .expect("render base cashier raster image");
        let transfer_image = render_classic_non_customer_raster_exact_ttf(&transfer_doc, &cfg)
            .expect("render cashier transfer raster image");

        assert!(
            transfer_image.height() > base_image.height(),
            "cashier raster receipt should grow when transferred staff audit lines are rendered"
        );
    }

    #[test]
    fn classic_shift_checkout_raster_exact_expands_for_staff_payout_lines() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };
        let base_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-CASHIER-PAYOUT-BASE".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Cashier Base".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            cash_sales: 80.0,
            card_sales: 40.5,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let payout_doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            staff_payouts_total: 34.0,
            staff_payout_lines: vec![StaffPayoutLine {
                staff_name: "Driver One".to_string(),
                role_type: "driver".to_string(),
                amount: 34.0,
            }],
            ..match &base_doc {
                ReceiptDocument::ShiftCheckout(doc) => doc.clone(),
                _ => unreachable!(),
            }
        });

        let base_image = render_classic_non_customer_raster_exact_ttf(&base_doc, &cfg)
            .expect("render base cashier raster image");
        let payout_image = render_classic_non_customer_raster_exact_ttf(&payout_doc, &cfg)
            .expect("render cashier payout raster image");

        assert!(
            payout_image.height() > base_image.height(),
            "cashier raster receipt should grow when staff payout lines are rendered"
        );
    }

    #[test]
    fn text_cashier_shift_checkout_renders_cashier_breakdown_and_payout_lines() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            shift_id: "SHIFT-CASHIER-TEXT".to_string(),
            role_type: "cashier".to_string(),
            staff_name: "Cashier Text".to_string(),
            terminal_name: "Front Counter".to_string(),
            check_in: "2026-03-05T08:00:00Z".to_string(),
            check_out: "2026-03-05T16:00:00Z".to_string(),
            orders_count: 12,
            sales_amount: 120.5,
            total_expenses: 8.0,
            cash_refunds: 1.5,
            opening_amount: 50.0,
            cash_sales: 80.0,
            card_sales: 40.5,
            cash_drops: 5.0,
            driver_cash_given: 20.0,
            staff_payouts_total: 34.0,
            staff_payout_lines: vec![StaffPayoutLine {
                staff_name: "Driver One".to_string(),
                role_type: "driver".to_string(),
                amount: 34.0,
            }],
            transferred_staff_count: 1,
            transferred_staff_returns: 60.0,
            expected_amount: Some(161.0),
            closing_amount: Some(160.0),
            variance_amount: Some(-1.0),
            ..ShiftCheckoutDoc::default()
        });
        let text = String::from_utf8_lossy(&render_escpos(&doc, &cfg).bytes).to_string();

        assert!(text.contains("Cash Sales"));
        assert!(text.contains("Card Sales"));
        assert!(text.contains("Staff Payouts"));
        assert!(text.contains("Counted Cash"));
        assert!(text.contains("STAFF PAYOUTS"));
        assert!(text.contains("Driver One"));
    }

    #[test]
    fn html_non_customer_receipts_hide_internal_shift_ids_and_show_display_metadata() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            ..LayoutConfig::default()
        };

        let shift_html = render_html(
            &ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
                shift_id: "shift-serial-999".to_string(),
                role_type: "cashier".to_string(),
                staff_name: "Staff".to_string(),
                terminal_name: "Front Counter".to_string(),
                check_in: "2026-03-05T08:00:00Z".to_string(),
                check_out: "2026-03-05T16:00:00Z".to_string(),
                orders_count: 12,
                sales_amount: 120.5,
                total_expenses: 8.0,
                cash_refunds: 1.5,
                opening_amount: 50.0,
                expected_amount: Some(161.0),
                closing_amount: Some(160.0),
                variance_amount: Some(-1.0),
                ..ShiftCheckoutDoc::default()
            }),
            &cfg,
        );
        assert!(shift_html.contains("Role"));
        assert!(shift_html.contains("Cashier"));
        assert!(shift_html.contains("Front Counter"));
        assert!(!shift_html.contains("shift-serial-999"));

        let z_report_html = render_html(
            &ReceiptDocument::ZReport(ZReportDoc {
                report_id: "ZR-1".to_string(),
                report_date: "2026-03-05".to_string(),
                generated_at: "2026-03-05T23:59:00Z".to_string(),
                shift_ref: String::new(),
                shift_count: Some(4),
                terminal_name: "Main POS".to_string(),
                total_orders: 120,
                gross_sales: 980.0,
                net_sales: 880.0,
                cash_sales: 500.0,
                card_sales: 380.0,
                refunds_total: 10.0,
                voids_total: 4.0,
                discounts_total: 6.0,
                expenses_total: 15.0,
                cash_variance: -1.0,
                ..ZReportDoc::default()
            }),
            &cfg,
        );
        assert!(z_report_html.contains("Shifts"));
        assert!(z_report_html.contains("Main POS"));
        assert!(!z_report_html.contains("snapshot"));
    }

    #[test]
    fn font_type_selects_expected_escpos_font_command() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-FONT".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });

        let cfg_a = LayoutConfig {
            font_type: FontType::A,
            ..LayoutConfig::default()
        };
        let cfg_b = LayoutConfig {
            font_type: FontType::B,
            ..LayoutConfig::default()
        };

        let out_a = render_escpos(&doc, &cfg_a);
        let out_b = render_escpos(&doc, &cfg_b);
        assert!(count_sequence(&out_a.bytes, &[0x1B, 0x4D, 0x00]) >= 1);
        assert!(count_sequence(&out_b.bytes, &[0x1B, 0x4D, 0x01]) >= 1);
    }

    #[test]
    fn kitchen_modern_receipt_keeps_prominent_order_identifier() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Modern,
            paper_width: PaperWidth::Mm80,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::KitchenTicket(KitchenTicketDoc {
            order_number: "KT-19".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-02-24T12:30:00Z".to_string(),
            ..KitchenTicketDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("KITCHEN TICKET"));
        assert!(text.contains("Order #KT-19"));
        assert!(text.contains("Type"));
        assert!(text.contains("Date"));
    }

    #[test]
    fn star_safe_text_profile_emits_no_gs_size_commands() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::SafeText,
            detected_brand: crate::printers::PrinterBrand::Star,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-90".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![
                TotalsLine {
                    label: "Subtotal".to_string(),
                    amount: 9.2,
                    emphasize: false,
                    discount_percent: None,
                },
                TotalsLine {
                    label: "TOTAL".to_string(),
                    amount: 9.2,
                    emphasize: true,
                    discount_percent: None,
                },
            ],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        assert_eq!(count_sequence(&out.bytes, &[0x1D, 0x21]), 0);
    }

    #[test]
    fn safe_text_mode_keeps_amount_tokens_intact() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::SafeText,
            detected_brand: crate::printers::PrinterBrand::Star,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-91".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![
                ReceiptItem {
                    name: "Waffle".to_string(),
                    quantity: 1.0,
                    total: 9.2,
                    ..ReceiptItem::default()
                },
                ReceiptItem {
                    name: "Water".to_string(),
                    quantity: 1.0,
                    total: 1.5,
                    ..ReceiptItem::default()
                },
            ],
            totals: vec![
                TotalsLine {
                    label: "Subtotal".to_string(),
                    amount: 10.7,
                    emphasize: false,
                    discount_percent: None,
                },
                TotalsLine {
                    label: "TOTAL".to_string(),
                    amount: 10.7,
                    emphasize: true,
                    discount_percent: None,
                },
            ],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 10.7,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let out = render_escpos(&doc, &cfg);
        let text = String::from_utf8_lossy(&out.bytes);
        assert!(text.contains("9.20"));
        assert!(text.contains("10.70"));
    }

    #[test]
    fn classic_and_modern_keep_shared_section_order() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-92".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 9.2,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let classic = LayoutConfig {
            template: ReceiptTemplate::Classic,
            command_profile: CommandProfile::SafeText,
            ..LayoutConfig::default()
        };
        let modern = LayoutConfig {
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::SafeText,
            ..LayoutConfig::default()
        };

        // Modern: ORDER < TOTAL < PAYMENT
        {
            let out = render_escpos(&doc, &modern);
            let text = String::from_utf8_lossy(&out.bytes);
            let items = text.find("ORDER").unwrap_or(usize::MAX);
            let total = text.find("TOTAL").unwrap_or(usize::MAX);
            let payment = text.find("PAYMENT").unwrap_or(usize::MAX);
            assert!(items < total);
            assert!(total < payment);
        }
        // Classic: ITEMS < TOTAL < "Payment method"
        {
            let out = render_escpos(&doc, &classic);
            let text = String::from_utf8_lossy(&out.bytes);
            let items = text.find("ITEMS").unwrap_or(usize::MAX);
            let total = text.find("TOTAL").unwrap_or(usize::MAX);
            let payment_method = text.find("Payment method").unwrap_or(usize::MAX);
            assert!(items < total);
            assert!(total < payment_method);
        }
    }

    #[test]
    fn modern_compact_density_emits_fewer_blank_line_groups_than_spacious() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-92D".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 9.2,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let compact = LayoutConfig {
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::SafeText,
            layout_density: LayoutDensity::Compact,
            ..LayoutConfig::default()
        };
        let spacious = LayoutConfig {
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::SafeText,
            layout_density: LayoutDensity::Spacious,
            ..LayoutConfig::default()
        };

        let compact_text =
            String::from_utf8_lossy(&render_escpos(&doc, &compact).bytes).to_string();
        let spacious_text =
            String::from_utf8_lossy(&render_escpos(&doc, &spacious).bytes).to_string();

        // Spacious may add extra focus_spacing_lines that compact omits
        assert!(count_text(&compact_text, "\n\n") <= count_text(&spacious_text, "\n\n"));
    }

    #[test]
    fn classic_and_modern_have_distinct_header_decoration_in_safe_text_mode() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "A-93".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-02-24T10:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 9.2,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });

        let classic = LayoutConfig {
            template: ReceiptTemplate::Classic,
            command_profile: CommandProfile::SafeText,
            ..LayoutConfig::default()
        };
        let modern = LayoutConfig {
            template: ReceiptTemplate::Modern,
            command_profile: CommandProfile::SafeText,
            ..LayoutConfig::default()
        };

        let classic_text =
            String::from_utf8_lossy(&render_escpos(&doc, &classic).bytes).to_string();
        let modern_text = String::from_utf8_lossy(&render_escpos(&doc, &modern).bytes).to_string();

        // Modern uses "ORDER" section header, classic uses "ITEMS"
        assert!(modern_text.contains("ORDER"));
        assert!(classic_text.contains("ITEMS"));
        // Classic uses box-drawing rules; Modern uses dash rules
        assert!(!classic_text.contains("===="));
        assert!(!modern_text.contains("===="));
        // Classic no longer has star line at top
        assert!(!classic_text.contains("* * *"));
    }

    #[test]
    fn text_scale_affects_raster_preset_sizes() {
        let small = LayoutConfig {
            text_scale: 0.8,
            template: ReceiptTemplate::Classic,
            ..LayoutConfig::default()
        };
        let large = LayoutConfig {
            text_scale: 2.0,
            template: ReceiptTemplate::Classic,
            ..LayoutConfig::default()
        };
        let preset_small = raster_exact_preset_for_layout(&small);
        let preset_large = raster_exact_preset_for_layout(&large);
        // Larger text_scale must produce larger item font sizes
        assert!(
            preset_large.item_style.size_px > preset_small.item_style.size_px,
            "large text_scale ({}) should have bigger item font than small ({})",
            preset_large.item_style.size_px,
            preset_small.item_style.size_px,
        );
        assert!(
            preset_large.total_style.size_px > preset_small.total_style.size_px,
            "large text_scale ({}) should have bigger total font than small ({})",
            preset_large.total_style.size_px,
            preset_small.total_style.size_px,
        );
    }

    #[test]
    fn text_scale_default_matches_legacy_hardcoded_value() {
        // Default text_scale=1.25 must produce the same preset as the old
        // hardcoded classic_scale=1.25 path when using Classic template.
        let default_cfg = LayoutConfig::default();
        assert!(
            (default_cfg.text_scale - 1.25).abs() < f32::EPSILON,
            "default text_scale should be 1.25, got {}",
            default_cfg.text_scale
        );

        // Classic template applies text_scale: base 30px * 1.25 = 37.5
        let classic_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            ..LayoutConfig::default()
        };
        let preset = raster_exact_preset_for_layout(&classic_cfg);
        assert!(
            (preset.item_style.size_px - 37.5).abs() < 0.01,
            "classic item_style.size_px should be 37.5px (30 * 1.25), got {}",
            preset.item_style.size_px,
        );

        // Modern template ignores text_scale: base 30px * 1.0 = 30
        let modern_preset = raster_exact_preset_for_layout(&default_cfg);
        assert!(
            (modern_preset.item_style.size_px - 30.0).abs() < 0.01,
            "modern item_style.size_px should be 30px (unscaled), got {}",
            modern_preset.item_style.size_px,
        );
    }

    #[test]
    fn modern_template_ignores_text_scale_for_raster() {
        // Modern template should use scale=1.0 regardless of text_scale
        let modern_low = LayoutConfig {
            text_scale: 0.8,
            template: ReceiptTemplate::Modern,
            ..LayoutConfig::default()
        };
        let modern_high = LayoutConfig {
            text_scale: 2.0,
            template: ReceiptTemplate::Modern,
            ..LayoutConfig::default()
        };
        let preset_low = raster_exact_preset_for_layout(&modern_low);
        let preset_high = raster_exact_preset_for_layout(&modern_high);
        // Modern ignores text_scale, so presets should be identical
        assert_eq!(
            preset_low.item_style.size_px, preset_high.item_style.size_px,
            "Modern template should ignore text_scale: low={}, high={}",
            preset_low.item_style.size_px, preset_high.item_style.size_px,
        );
    }

    #[test]
    fn html_render_includes_text_and_logo_scale_in_css() {
        let cfg = LayoutConfig {
            text_scale: 1.5,
            logo_scale: 1.5,
            organization_name: "Test Store".to_string(),
            show_logo: true,
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-1".to_string(),
            order_type: "dine-in".to_string(),
            created_at: "2026-03-09".to_string(),
            ..OrderReceiptDoc::default()
        });
        let html = render_html(&doc, &cfg);

        // text_scale=1.5: base store name font 12px * 1.5 = 18px
        assert!(
            html.contains("18px"),
            "HTML should contain 18px for store name at text_scale=1.5"
        );

        // logo_scale=1.5: logo circle 60 * 1.5 = 90px
        assert!(
            html.contains("90px"),
            "HTML should contain 90px for logo circle at logo_scale=1.5"
        );

        // Verify default scales produce default sizes
        let default_cfg = LayoutConfig {
            organization_name: "Test Store".to_string(),
            show_logo: true,
            ..LayoutConfig::default()
        };
        let default_html = render_html(&doc, &default_cfg);
        // text_scale=1.25: base 12 * 1.25 = 15px for store name
        assert!(
            default_html.contains("15px"),
            "Default HTML should contain 15px for store name at text_scale=1.25"
        );
        // logo_scale=1.0: logo circle 60 * 1.0 = 60px
        assert!(
            default_html.contains("60px"),
            "Default HTML should contain 60px for logo circle at logo_scale=1.0"
        );
    }

    #[test]
    fn classic_html_preview_reflects_typography_presets() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            font_type: FontType::B,
            layout_density: LayoutDensity::Spacious,
            header_emphasis: HeaderEmphasis::Normal,
            organization_name: "Test Store".to_string(),
            ..LayoutConfig::default()
        };
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-3".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09".to_string(),
            ..OrderReceiptDoc::default()
        });

        let html = render_html(&doc, &cfg);

        assert!(html.contains("line-height: 2.05;"));
        assert!(html.contains("font-weight: 500;"));
        assert!(html.contains("letter-spacing: 1.5px;"));
        assert!(html.contains("margin: 12px 0 9px;"));
    }

    #[test]
    fn raster_exact_preview_data_url_changes_with_text_scale() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-2".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let small_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            text_scale: 0.8,
            ..LayoutConfig::default()
        };
        let large_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            text_scale: 1.8,
            ..LayoutConfig::default()
        };

        let (small, small_warnings) =
            render_classic_raster_exact_preview_data_url(&doc, &small_cfg)
                .expect("small preview should render");
        let (large, large_warnings) =
            render_classic_raster_exact_preview_data_url(&doc, &large_cfg)
                .expect("large preview should render");

        assert!(small_warnings.is_empty());
        assert!(large_warnings.is_empty());
        assert_ne!(
            small, large,
            "text scale should change raster preview output"
        );
    }

    #[test]
    fn raster_exact_preview_data_url_changes_with_logo_scale() {
        let mut encoded = Vec::new();
        let logo = image::DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
            220,
            220,
            image::Luma([0]),
        ));
        logo.write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png)
            .expect("encode logo");
        let logo_data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(encoded)
        );
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-3".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let small_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            show_logo: true,
            logo_url: Some(logo_data_url.clone()),
            logo_scale: 0.5,
            ..LayoutConfig::default()
        };
        let large_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            show_logo: true,
            logo_url: Some(logo_data_url),
            logo_scale: 1.8,
            ..LayoutConfig::default()
        };

        let (small, small_warnings) =
            render_classic_raster_exact_preview_data_url(&doc, &small_cfg)
                .expect("small logo preview should render");
        let (large, large_warnings) =
            render_classic_raster_exact_preview_data_url(&doc, &large_cfg)
                .expect("large logo preview should render");

        assert!(small_warnings.is_empty());
        assert!(large_warnings.is_empty());
        assert_ne!(
            small, large,
            "logo scale should change raster preview output"
        );
    }

    #[test]
    fn raster_exact_preview_data_url_changes_with_layout_density() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-4".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let compact_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            layout_density: LayoutDensity::Compact,
            ..LayoutConfig::default()
        };
        let spacious_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            layout_density: LayoutDensity::Spacious,
            ..LayoutConfig::default()
        };

        let (compact, _) = render_classic_raster_exact_preview_data_url(&doc, &compact_cfg)
            .expect("compact preview should render");
        let (spacious, _) = render_classic_raster_exact_preview_data_url(&doc, &spacious_cfg)
            .expect("spacious preview should render");

        assert_ne!(
            compact, spacious,
            "layout density should change raster preview output"
        );
    }

    #[test]
    fn raster_exact_preview_data_url_changes_with_header_emphasis() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-5".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let normal_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            header_emphasis: HeaderEmphasis::Normal,
            ..LayoutConfig::default()
        };
        let strong_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            header_emphasis: HeaderEmphasis::Strong,
            ..LayoutConfig::default()
        };

        let (normal, _) = render_classic_raster_exact_preview_data_url(&doc, &normal_cfg)
            .expect("normal header preview should render");
        let (strong, _) = render_classic_raster_exact_preview_data_url(&doc, &strong_cfg)
            .expect("strong header preview should render");

        assert_ne!(
            normal, strong,
            "header emphasis should change raster preview output"
        );
    }

    #[test]
    fn raster_exact_preview_data_url_changes_with_body_boldness() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-6".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            items: vec![ReceiptItem {
                name: "Waffle".to_string(),
                quantity: 1.0,
                total: 9.2,
                ..ReceiptItem::default()
            }],
            totals: vec![TotalsLine {
                label: "TOTAL".to_string(),
                amount: 9.2,
                emphasize: true,
                discount_percent: None,
            }],
            payments: vec![PaymentLine {
                label: "Cash".to_string(),
                amount: 9.2,
                detail: None,
            }],
            ..OrderReceiptDoc::default()
        });
        let normal_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            body_font_weight: 400,
            ..LayoutConfig::default()
        };
        let bold_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            body_font_weight: 800,
            ..LayoutConfig::default()
        };

        let (normal, _) = render_classic_raster_exact_preview_data_url(&doc, &normal_cfg)
            .expect("normal body preview should render");
        let (bold, _) = render_classic_raster_exact_preview_data_url(&doc, &bold_cfg)
            .expect("bold body preview should render");

        assert_ne!(
            normal, bold,
            "body boldness should change raster preview output"
        );
    }

    #[test]
    fn raster_exact_delivery_receipt_grows_when_delivery_fields_are_present() {
        let base_doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-7".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let delivery_doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-8".to_string(),
            order_type: "delivery".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            customer_phone: Some("6900000000".to_string()),
            delivery_address: Some("Main St 12".to_string()),
            driver_name: Some("Nikos Driver".to_string()),
            ..OrderReceiptDoc::default()
        });
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };

        let base = render_classic_customer_raster_exact_ttf(&base_doc, &cfg)
            .expect("base delivery preview should render");
        let with_fields = render_classic_customer_raster_exact_ttf(&delivery_doc, &cfg)
            .expect("delivery fields preview should render");

        assert!(
            with_fields.height() > base.height(),
            "delivery block should increase raster receipt height"
        );
    }

    fn pickup_receipt_docs_for_customer_block_parity(
    ) -> (OrderReceiptDoc, OrderReceiptDoc, OrderReceiptDoc) {
        // Same order_number/created_at on all three so the customer_name/phone
        // fields are the only variable feeding the rendered output.
        let base = OrderReceiptDoc {
            order_number: "S-20".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        };
        let named = OrderReceiptDoc {
            customer_name: Some("Maria Papadopoulou".to_string()),
            customer_phone: Some("6900000001".to_string()),
            ..base.clone()
        };
        let whitespace_only = OrderReceiptDoc {
            customer_name: Some("   ".to_string()),
            customer_phone: Some("".to_string()),
            ..base.clone()
        };
        (base, named, whitespace_only)
    }

    #[test]
    fn raster_exact_ttf_pickup_receipt_grows_when_saved_customer_name_is_present() {
        // Regression: the classic raster (physical print) path only drew the
        // saved customer name on delivery and kiosk slips. A pickup order
        // with a name attached via "Add Customer" printed nothing to call
        // the customer by, even though HTML previews already rendered it.
        let (base, named, whitespace_only) = pickup_receipt_docs_for_customer_block_parity();
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };

        let base_img =
            render_classic_customer_raster_exact_ttf(&ReceiptDocument::OrderReceipt(base), &cfg)
                .expect("base pickup preview should render");
        let named_img =
            render_classic_customer_raster_exact_ttf(&ReceiptDocument::OrderReceipt(named), &cfg)
                .expect("pickup preview with saved customer should render");
        let whitespace_img = render_classic_customer_raster_exact_ttf(
            &ReceiptDocument::OrderReceipt(whitespace_only),
            &cfg,
        )
        .expect("pickup preview with blank customer fields should render");

        assert!(
            named_img.height() > base_img.height(),
            "pickup customer block should increase raster receipt height"
        );
        assert_eq!(
            whitespace_img, base_img,
            "whitespace-only saved contact must not print an empty customer block"
        );
    }

    #[test]
    fn raster_exact_bitmap_pickup_receipt_grows_when_saved_customer_name_is_present() {
        let (base, named, whitespace_only) = pickup_receipt_docs_for_customer_block_parity();
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..LayoutConfig::default()
        };

        let base_img =
            render_classic_customer_raster_exact_bitmap(&ReceiptDocument::OrderReceipt(base), &cfg)
                .expect("base pickup preview should render");
        let named_img = render_classic_customer_raster_exact_bitmap(
            &ReceiptDocument::OrderReceipt(named),
            &cfg,
        )
        .expect("pickup preview with saved customer should render");
        let whitespace_img = render_classic_customer_raster_exact_bitmap(
            &ReceiptDocument::OrderReceipt(whitespace_only),
            &cfg,
        )
        .expect("pickup preview with blank customer fields should render");

        assert!(
            named_img.height() > base_img.height(),
            "pickup customer block should increase bitmap raster receipt height"
        );
        assert_eq!(
            whitespace_img, base_img,
            "whitespace-only saved contact must not print an empty customer block"
        );
    }

    #[test]
    fn pickup_customer_block_lines_returns_name_and_phone_for_non_delivery_non_kiosk_orders() {
        let doc = OrderReceiptDoc {
            order_type: "pickup".to_string(),
            customer_name: Some("Maria Papadopoulou".to_string()),
            customer_phone: Some("6900000001".to_string()),
            ..OrderReceiptDoc::default()
        };
        let lines = pickup_customer_block_lines(&doc, "en");
        assert_eq!(
            lines,
            vec![("Customer", "Maria Papadopoulou"), ("Phone", "6900000001")]
        );
    }

    #[test]
    fn pickup_customer_block_lines_is_empty_when_no_customer_is_saved() {
        let doc = OrderReceiptDoc {
            order_type: "pickup".to_string(),
            ..OrderReceiptDoc::default()
        };
        assert!(pickup_customer_block_lines(&doc, "en").is_empty());
    }

    #[test]
    fn raster_exact_preview_returns_logo_fallback_warning_when_source_missing() {
        let doc = ReceiptDocument::OrderReceipt(OrderReceiptDoc {
            order_number: "S-9".to_string(),
            order_type: "pickup".to_string(),
            created_at: "2026-03-09T18:00:00Z".to_string(),
            ..OrderReceiptDoc::default()
        });
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            show_logo: true,
            logo_url: None,
            ..LayoutConfig::default()
        };

        let (_, warnings) = render_classic_raster_exact_preview_data_url(&doc, &cfg)
            .expect("preview with missing logo should render");

        assert!(
            warnings
                .iter()
                .any(|warning| warning.code == "logo_text_fallback"),
            "expected logo fallback warning when logo is enabled without a source"
        );
    }

    /// Founder 07/09/2026: the order note reached the paper as
    /// «_Σημείωση: Θα περάσω σε 15'_» — the underline markers are drawn, not
    /// interpreted, on this slip. It leads with *** instead, and only here.
    #[test]
    fn kiosk_order_note_leads_with_stars_and_drops_the_underscores() {
        let rendered = kiosk_order_note_display("el", "Θα περάσω σε 15'");

        assert!(
            rendered.starts_with("***"),
            "expected the kiosk marker, got {rendered}"
        );
        assert!(
            !rendered.contains('_'),
            "underscores must not reach the paper, got {rendered}"
        );
        assert!(rendered.ends_with("Θα περάσω σε 15'"), "got {rendered}");
    }

    /// The delivery block is dropped only when the customer block above really
    /// carried the address — never for another slip type, and never when there
    /// was nothing to print, which would lose the address entirely.
    #[test]
    fn kiosk_delivery_block_is_dropped_only_when_the_customer_block_covered_it() {
        let kiosk_delivery = OrderReceiptDoc {
            kiosk_slip: true,
            order_type: "delivery".to_string(),
            customer_name: Some("Endrit Bashi".to_string()),
            delivery_address: Some("Κωνσταντινουπόλεως 62".to_string()),
            ..OrderReceiptDoc::default()
        };
        assert!(kiosk_block_covers_delivery(&kiosk_delivery, "el"));

        // Same order, but not a kiosk slip: efood/delivery prints are untouched.
        let platform_delivery = OrderReceiptDoc {
            kiosk_slip: false,
            ..kiosk_delivery.clone()
        };
        assert!(!kiosk_block_covers_delivery(&platform_delivery, "el"));

        // A kiosk pickup has no delivery section to repeat in the first place.
        let kiosk_pickup = OrderReceiptDoc {
            order_type: "pickup".to_string(),
            ..kiosk_delivery.clone()
        };
        assert!(!kiosk_block_covers_delivery(&kiosk_pickup, "el"));

        // Nothing to show above: the delivery section must still print, or the
        // address disappears from the slip altogether.
        let kiosk_delivery_without_contact = OrderReceiptDoc {
            kiosk_slip: true,
            order_type: "delivery".to_string(),
            ..OrderReceiptDoc::default()
        };
        assert!(!kiosk_block_covers_delivery(
            &kiosk_delivery_without_contact,
            "el"
        ));
    }

    const GIFT_CLOSE_PRINT_KEYS: [&str; 6] = [
        "Ordinary expected",
        "Gift card liability cash",
        "Currency",
        "Close confirmed",
        "Ordinary adjustment",
        "Gift card drawer closes (confirmed)",
    ];

    const GIFT_CLOSED_AT: &str = "2026-09-30T18:05:00Z";
    /// `GIFT_CLOSED_AT` on an Athens store's clock (`gift_close_text_cfg`).
    const GIFT_CLOSED_AT_ATHENS: &str = "30/09/2026 21:05";

    fn sample_gift_close_line() -> GiftCloseDrawerLine {
        GiftCloseDrawerLine {
            staff_name: Some("Maria Gift".to_string()),
            currency: "EUR".to_string(),
            ordinary_expected_cents: 12_345,
            gift_liability_cash_cents: 2_000,
            expected_cents: 14_345,
            counted_cents: 14_000,
            variance_cents: -345,
            canonical_closed_at: GIFT_CLOSED_AT.to_string(),
        }
    }

    /// Ordinary cashier movements summing to 123.45 (50.00 + 88.80 - 4.10 - 11.25).
    /// Expected/counted/variance already hold the canonical figures, as print.rs
    /// sets them for a gift-bound original.
    fn sample_gift_checkout(
        role_type: &str,
        gift_close: Option<GiftCloseDrawerLine>,
    ) -> ReceiptDocument {
        ReceiptDocument::ShiftCheckout(ShiftCheckoutDoc {
            currency: Some(
                gift_close
                    .as_ref()
                    .map(|line| line.currency.clone())
                    .unwrap_or_else(|| "EUR".to_string()),
            ),
            shift_id: "SHIFT-GIFT".to_string(),
            role_type: role_type.to_string(),
            staff_name: "Maria Gift".to_string(),
            terminal_name: "Front".to_string(),
            check_in: "2026-09-30T08:00:00Z".to_string(),
            check_out: GIFT_CLOSED_AT.to_string(),
            orders_count: 9,
            sales_amount: 211.10,
            cash_sales: 88.80,
            card_sales: 122.30,
            opening_amount: 50.0,
            cash_refunds: 4.10,
            total_expenses: 11.25,
            expected_amount: Some(143.45),
            closing_amount: Some(140.0),
            variance_amount: Some(-3.45),
            // Tips print only when received (founder, 13/10/2026); the gift
            // tests use this line as the end of the drawer block.
            tips_received: 2.50,
            gift_close,
            ..ShiftCheckoutDoc::default()
        })
    }

    /// Drawer equation: 100.00 + 500.00 + 0.00 - 15.00 = 585.00 ordinary, plus
    /// 20.00 gift liability cash and a 0.50 ordinary adjustment = 605.50.
    fn sample_gift_z_report(with_gift: bool) -> ZReportDoc {
        let mut doc = ZReportDoc {
            currency: Some("EUR".to_string()),
            report_id: "ZR-GIFT".to_string(),
            report_date: "2026-09-30".to_string(),
            generated_at: "2026-09-30T23:59:00Z".to_string(),
            shift_count: Some(2),
            terminal_name: "Front".to_string(),
            total_orders: 40,
            gross_sales: 980.0,
            net_sales: 880.0,
            cash_sales: 500.0,
            card_sales: 380.0,
            discounts_total: 6.0,
            opening_cash: 100.0,
            expenses_total: 15.0,
            expected_cash: 605.50,
            closing_cash: 602.05,
            cash_variance: -3.45,
            ..ZReportDoc::default()
        };
        if with_gift {
            doc.gift_liability_cash_cents = 2_000;
            doc.gift_ordinary_adjustment_cents = 50;
            doc.gift_close_lines = vec![sample_gift_close_line()];
        }
        doc
    }

    /// Terminal configured with another currency symbol: gift rows must still
    /// print the close's own code.
    fn gift_close_text_cfg() -> LayoutConfig {
        LayoutConfig {
            detected_brand: crate::printers::PrinterBrand::Epson,
            template: ReceiptTemplate::Classic,
            language: "en".to_string(),
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            currency_symbol: "$".to_string(),
            footer_text: None,
            store_time_zone: Some(chrono_tz::Europe::Athens),
            ..LayoutConfig::default()
        }
    }

    fn escpos_text(doc: &ReceiptDocument, cfg: &LayoutConfig) -> String {
        let bytes = render_escpos(doc, cfg).bytes;
        let mut text = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            let remaining = &bytes[index..];
            // Decode the inline euro switch and its restore so amounts are
            // contiguous in assertions. Dedicated tests check the raw bytes.
            let euro_sequence_len = if remaining.len() >= 7
                && remaining.starts_with(&[0x1B, 0x74, 19, 0xD5, 0x1B, 0x74])
            {
                7
            } else if remaining.len() >= 9
                && remaining.starts_with(&[0x1B, 0x1D, 0x74, 4, 0xD5, 0x1B, 0x1D, 0x74])
            {
                9
            } else {
                0
            };
            if euro_sequence_len > 0 {
                text.extend_from_slice("\u{20AC}".as_bytes());
                index += euro_sequence_len;
            } else {
                text.push(bytes[index]);
                index += 1;
            }
        }
        String::from_utf8_lossy(&text).to_string()
    }

    fn slice_between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
        let from = text
            .find(start)
            .unwrap_or_else(|| panic!("missing {start:?} in:\n{text}"));
        let to = text[from..]
            .find(end)
            .map(|offset| from + offset)
            .unwrap_or_else(|| panic!("missing {end:?} after {start:?} in:\n{text}"));
        &text[from..to]
    }

    #[test]
    fn gift_close_labels_are_translated_for_every_receipt_language() {
        for key in GIFT_CLOSE_PRINT_KEYS {
            assert_eq!(receipt_label("en", key), key);
        }
        for lang in ["el", "de", "fr", "it", "sq"] {
            for key in GIFT_CLOSE_PRINT_KEYS {
                let translated = receipt_label(lang, key);
                assert!(!translated.trim().is_empty(), "{lang}: {key} is empty");
                assert_ne!(translated, key, "{lang}: {key} is untranslated");
            }
        }
        assert_eq!(
            receipt_label("el", "Gift card liability cash"),
            "Μετρητά υποχρέωσης δωροκαρτών"
        );
    }

    #[test]
    fn gift_close_amounts_format_integer_cents_with_the_close_currency_code() {
        assert_eq!(gift_close_amount(14_345, "EUR", false), "143.45 €");
        assert_eq!(gift_close_amount(-345, "EUR", false), "-3.45 €");
        assert_eq!(gift_close_amount(-5, " EUR ", true), "-0,05 €");
        assert_eq!(gift_close_amount(0, "EUR", false), "0.00 €");
        assert_eq!(gift_close_amount(2_000, "", false), "20.00");
        assert_eq!(gift_close_movement(2_000, "EUR", false), "+20.00 €");
        assert_eq!(gift_close_movement(-50, "EUR", true), "-0,50 €");
        assert_eq!(
            gift_close_amount(i64::MIN, "EUR", false),
            "-92233720368547758.08 €"
        );

        let euro = sample_gift_close_line();
        let lek = GiftCloseDrawerLine {
            currency: "ALL".to_string(),
            ..euro.clone()
        };
        let mut doc = ZReportDoc {
            gift_close_lines: vec![euro.clone(), euro.clone()],
            ..ZReportDoc::default()
        };
        assert_eq!(z_report_gift_currency(&doc), "EUR");
        doc.gift_close_lines.push(lek);
        assert_eq!(z_report_gift_currency(&doc), "");
        doc.gift_close_lines.clear();
        assert_eq!(z_report_gift_currency(&doc), "");
    }

    #[test]
    fn gift_close_checkout_text_prints_the_canonical_drawer_in_the_close_currency() {
        let cfg = gift_close_text_cfg();
        let closed_at = GIFT_CLOSED_AT_ATHENS;
        let ordinary = escpos_text(&sample_gift_checkout("cashier", None), &cfg);
        let text = escpos_text(
            &sample_gift_checkout("cashier", Some(sample_gift_close_line())),
            &cfg,
        );

        let drawer = slice_between(&text, "Ordinary expected", "Tips Received");
        for expected in [
            "Ordinary expected",
            "123.45 €",
            "Gift card liability cash",
            "+20.00 €",
            "Expected",
            "143.45 €",
            "Counted Cash",
            "140.00 €",
            "Variance",
            "-3.45 €",
            "Currency",
            "Close confirmed",
            closed_at,
        ] {
            assert!(
                drawer.contains(expected),
                "missing {expected:?} in:\n{drawer}"
            );
        }
        assert!(!drawer.contains('$'), "terminal symbol leaked:\n{drawer}");
        // The gift rows replace the generic drawer lines; nothing is duplicated.
        assert!(!text.contains("Expected In Drawer"));
        assert!(!text.contains("N/A"));
        assert_eq!(text.matches("143.45").count(), 1);
        assert_eq!(text.matches("140.00").count(), 1);
        assert_eq!(text.matches("-3.45").count(), 1);

        // Ordinary movement rows (sales, cash/card sales, opening, refunds,
        // expenses) print byte-identically; the gift cash is never sales.
        let ordinary_head = &ordinary[..ordinary.find("Expected").expect("ordinary drawer")];
        let gift_head = &text[..text.find("Ordinary expected").expect("gift drawer")];
        assert_eq!(gift_head, ordinary_head);
        assert!(gift_head.contains("211.10"));
        assert!(gift_head.contains("88.80"));
        assert!(!text.contains("231.10"));
        assert!(!text.contains("108.80"));
        let ordinary_tail = &ordinary[ordinary.find("Tips Received").expect("ordinary tips")..];
        let gift_tail = &text[text.find("Tips Received").expect("gift tips")..];
        assert_eq!(gift_tail, ordinary_tail);

        // The generic (non-cashier) drawer layout gets the same replacement.
        let generic = escpos_text(
            &sample_gift_checkout("server", Some(sample_gift_close_line())),
            &cfg,
        );
        assert!(generic.contains("Gift card liability cash"));
        assert!(generic.contains("143.45 €"));
        assert!(!generic.contains("Closing"));
        assert!(!generic.contains("Expected In Drawer"));
    }

    #[test]
    fn gift_close_checkout_html_prints_the_canonical_drawer_in_the_close_currency() {
        let cfg = gift_close_text_cfg();
        let close_row = format!(
            "<span>Close confirmed</span><span>{}</span>",
            GIFT_CLOSED_AT_ATHENS
        );
        let ordinary = render_html(&sample_gift_checkout("cashier", None), &cfg);
        let html = render_html(
            &sample_gift_checkout("cashier", Some(sample_gift_close_line())),
            &cfg,
        );

        for expected in [
            "<span>Ordinary expected</span><span>123.45 €</span>",
            "<span>Gift card liability cash</span><span>+20.00 €</span>",
            "<strong>Expected</strong><strong>143.45 €</strong>",
            "<span>Counted Cash</span><span>140.00 €</span>",
            "<span>Variance</span><span>-3.45 €</span>",
            "<span>Currency</span><span>EUR</span>",
            close_row.as_str(),
        ] {
            assert!(html.contains(expected), "missing {expected:?} in:\n{html}");
        }
        assert!(!html.contains("Expected In Drawer"));
        assert!(!html.contains("N/A"));
        assert_eq!(html.matches("143.45").count(), 1);

        let ordinary_head = &ordinary[..ordinary
            .find("<div class=\"line\"><span>Expected</span>")
            .expect("ordinary drawer")];
        let gift_head = &html[..html
            .find("<div class=\"line\"><span>Ordinary expected</span>")
            .expect("gift drawer")];
        assert_eq!(gift_head, ordinary_head);
        assert!(gift_head.contains("<span>Sales</span><span>211.10</span>"));
        assert!(gift_head.contains("<span>Cash Sales</span><span>88.80</span>"));
        assert!(!html.contains("231.10"));
        assert!(!html.contains("108.80"));
        let tips = "<div class=\"line\"><span>Tips Received</span>";
        assert_eq!(
            &html[html.find(tips).expect("gift tips")..],
            &ordinary[ordinary.find(tips).expect("ordinary tips")..]
        );
    }

    #[test]
    fn gift_close_checkout_raster_renders_and_differs_from_the_ordinary_checkout() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            currency_symbol: "$".to_string(),
            ..LayoutConfig::default()
        };
        let ordinary = render_classic_non_customer_raster_exact_ttf(
            &sample_gift_checkout("cashier", None),
            &cfg,
        )
        .expect("render ordinary checkout");
        let gift = render_classic_non_customer_raster_exact_ttf(
            &sample_gift_checkout("cashier", Some(sample_gift_close_line())),
            &cfg,
        )
        .expect("render gift checkout");

        assert!(
            gift.height() > ordinary.height(),
            "gift drawer rows must reach the raster receipt"
        );
    }

    #[test]
    fn gift_close_z_report_text_adds_gift_rows_without_touching_sales() {
        let cfg = gift_close_text_cfg();
        let closed_at = GIFT_CLOSED_AT_ATHENS;
        let ordinary = escpos_text(&ReceiptDocument::ZReport(sample_gift_z_report(false)), &cfg);
        let text = escpos_text(&ReceiptDocument::ZReport(sample_gift_z_report(true)), &cfg);

        // Everything before the drawer (gross, net, discounts, payments) and the
        // daily totals (orders, cash, card, net) print byte-identically.
        let ordinary_head = &ordinary[..ordinary.find("CASH DRAWER").expect("drawer")];
        assert_eq!(
            &text[..text.find("CASH DRAWER").expect("drawer")],
            ordinary_head
        );
        assert!(ordinary_head.contains("980.00"));
        assert_eq!(
            &text[text.rfind("TOTAL").expect("totals")..],
            &ordinary[ordinary.rfind("TOTAL").expect("totals")..]
        );
        assert!(!text.contains("1000.00"));
        assert!(!text.contains("520.00"));

        let drawer = slice_between(&text, "CASH DRAWER", "Expected In Drawer");
        let all_cash_out = drawer.find("All Cash Out").expect("ordinary equation");
        let gift_row = drawer.find("Gift card liability cash").expect("gift row");
        let adjustment_row = drawer.find("Ordinary adjustment").expect("adjustment row");
        assert!(all_cash_out < gift_row && gift_row < adjustment_row);
        assert!(drawer.contains("+20.00 €"));
        assert!(drawer.contains("+0.50 €"));
        assert!(!drawer.contains('$'));
        assert!(text.contains("605.50"));

        let variance = text.find("Variance").expect("drawer variance");
        let section_start = text
            .find("Gift card drawer closes (confirmed)")
            .expect("gift close section");
        assert!(variance < section_start);
        let section = &text[section_start..text.rfind("TOTAL").expect("totals")];
        for expected in [
            "Staff",
            "Maria Gift",
            "Ordinary expected",
            "123.45 €",
            "Gift card liability cash",
            "+20.00 €",
            "143.45 €",
            "Counted Cash",
            "140.00 €",
            "-3.45 €",
            "Currency",
            "Close confirmed",
            closed_at,
        ] {
            assert!(
                section.contains(expected),
                "missing {expected:?} in:\n{section}"
            );
        }

        // No ordinary adjustment row when the frozen adjustment is zero.
        let without_adjustment = ZReportDoc {
            gift_ordinary_adjustment_cents: 0,
            ..sample_gift_z_report(true)
        };
        let text = escpos_text(&ReceiptDocument::ZReport(without_adjustment), &cfg);
        assert!(text.contains("Gift card liability cash"));
        assert!(!text.contains("Ordinary adjustment"));
    }

    #[test]
    fn gift_close_z_report_html_adds_gift_rows_without_touching_sales() {
        let cfg = gift_close_text_cfg();
        let close_row = format!(
            "<span>Close confirmed</span><span>{}</span>",
            GIFT_CLOSED_AT_ATHENS
        );
        let ordinary = render_html(&ReceiptDocument::ZReport(sample_gift_z_report(false)), &cfg);
        let html = render_html(&ReceiptDocument::ZReport(sample_gift_z_report(true)), &cfg);

        assert_eq!(
            &html[..html.find("CASH DRAWER").expect("drawer")],
            &ordinary[..ordinary.find("CASH DRAWER").expect("drawer")]
        );
        let totals = "<strong>TOTAL</strong>";
        assert_eq!(
            &html[html.rfind(totals).expect("totals")..],
            &ordinary[ordinary.rfind(totals).expect("totals")..]
        );
        assert!(!html.contains("1000.00"));
        assert!(!html.contains("520.00"));

        let drawer = slice_between(&html, "CASH DRAWER", "Expected In Drawer");
        assert!(drawer.contains("<span>Gift card liability cash</span><span>+20.00 €</span>"));
        assert!(drawer.contains("<span>Ordinary adjustment</span><span>+0.50 €</span>"));

        let section = slice_between(&html, "Gift card drawer closes (confirmed)", totals);
        for expected in [
            "<span>Staff</span><span>Maria Gift</span>",
            "<span>Ordinary expected</span><span>123.45 €</span>",
            "<span>Gift card liability cash</span><span>+20.00 €</span>",
            "<strong>Expected</strong><strong>143.45 €</strong>",
            "<span>Counted Cash</span><span>140.00 €</span>",
            "<span>Variance</span><span>-3.45 €</span>",
            "<span>Currency</span><span>EUR</span>",
            close_row.as_str(),
        ] {
            assert!(
                section.contains(expected),
                "missing {expected:?} in:\n{section}"
            );
        }
        assert!(
            html.find("Expected In Drawer").expect("drawer total")
                < html
                    .find("Gift card drawer closes (confirmed)")
                    .expect("section")
        );
    }

    #[test]
    fn twint_conditional_z_sections_reach_html_text_and_raster() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            currency_symbol: "CHF".into(),
            ..LayoutConfig::default()
        };
        let minimal = ZReportDoc {
            delivery_module_enabled: Some(false),
            twint_plugin_enabled: Some(false),
            ..ZReportDoc::default()
        };
        let document = ReceiptDocument::ZReport(minimal.clone());
        let html = render_html(&document, &cfg);
        let text = String::from_utf8_lossy(&render_escpos(&document, &cfg).bytes).to_string();
        for output in [&html, &text] {
            for absent in [
                "TWINT",
                "EXPENSES",
                "Delivery (",
                "Driver",
                "waiter",
                "STAFF",
                "Net Driver Cash",
                "All Cash Out",
            ] {
                assert!(!output.contains(absent), "unexpected {absent}");
            }
        }
        let base = render_classic_non_customer_raster_exact_ttf(&document, &cfg).unwrap();
        let mut enabled = minimal.clone();
        enabled.twint_plugin_enabled = Some(true);
        let enabled_doc = ReceiptDocument::ZReport(enabled.clone());
        // Founder, 13/10/2026: a payment method that took no payment prints
        // no row, even when its plugin is enabled.
        assert!(!render_html(&enabled_doc, &cfg).contains("TWINT"));
        assert!(
            !String::from_utf8_lossy(&render_escpos(&enabled_doc, &cfg).bytes).contains("TWINT")
        );
        assert_eq!(
            render_classic_non_customer_raster_exact_ttf(&enabled_doc, &cfg)
                .unwrap()
                .height(),
            base.height()
        );
        let mut paid_by_twint = enabled.clone();
        paid_by_twint.twint_payment_count = 1;
        paid_by_twint.twint_sales = 12.0;
        let paid_doc = ReceiptDocument::ZReport(paid_by_twint);
        assert!(render_html(&paid_doc, &cfg).contains("TWINT</span><span>12.00"));
        assert!(
            render_classic_non_customer_raster_exact_ttf(&paid_doc, &cfg)
                .unwrap()
                .height()
                > base.height()
        );
        enabled.twint_plugin_enabled = Some(false);
        enabled.twint_sales = 25.0;
        enabled.delivery_sales = 9.0;
        enabled.expenses_total = 2.0;
        enabled.staff_reports = vec![
            ZReportStaffEntry {
                name: "Historical driver".into(),
                role: "driver".into(),
                twint_amount: 25.0,
                total_amount: 25.0,
                ..ZReportStaffEntry::default()
            },
            ZReportStaffEntry {
                name: "Waiter present".into(),
                role: "waiter".into(),
                ..ZReportStaffEntry::default()
            },
        ];
        let recorded = ReceiptDocument::ZReport(enabled);
        for output in [
            render_html(&recorded, &cfg),
            String::from_utf8_lossy(&render_escpos(&recorded, &cfg).bytes).to_string(),
        ] {
            for present in [
                "TWINT",
                "EXPENSES",
                "Delivery (0)",
                "Historical driver",
                "Waiter present",
            ] {
                assert!(output.contains(present), "missing {present}");
            }
        }
        assert!(
            render_classic_non_customer_raster_exact_ttf(&recorded, &cfg)
                .unwrap()
                .height()
                > base.height()
        );
        let empty_driver = ZReportDoc {
            delivery_module_enabled: Some(false),
            staff_reports: vec![ZReportStaffEntry {
                name: "Hidden empty driver".into(),
                role: "driver".into(),
                ..ZReportStaffEntry::default()
            }],
            ..ZReportDoc::default()
        };
        assert!(z_report_visible_staff(&empty_driver).is_empty());
        assert!(
            !render_html(&ReceiptDocument::ZReport(empty_driver.clone()), &cfg).contains("STAFF")
        );
        assert_eq!(
            render_classic_non_customer_raster_exact_ttf(
                &ReceiptDocument::ZReport(empty_driver),
                &cfg
            )
            .unwrap()
            .height(),
            base.height()
        );
    }

    #[test]
    fn gift_close_z_report_raster_renders_and_differs_from_the_ordinary_report() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            currency_symbol: "$".to_string(),
            ..LayoutConfig::default()
        };
        let ordinary = render_classic_non_customer_raster_exact_ttf(
            &ReceiptDocument::ZReport(sample_gift_z_report(false)),
            &cfg,
        )
        .expect("render ordinary Z report");
        let gift = render_classic_non_customer_raster_exact_ttf(
            &ReceiptDocument::ZReport(sample_gift_z_report(true)),
            &cfg,
        )
        .expect("render gift Z report");

        assert!(
            gift.height() > ordinary.height(),
            "gift drawer rows must reach the raster Z report"
        );
    }

    #[test]
    fn ordinary_checkout_and_z_report_keep_their_layout_without_gift_close() {
        // Legacy snapshots without the new fields still deserialize, as ordinary.
        let mut checkout_value =
            serde_json::to_value(ShiftCheckoutDoc::default()).expect("serialize checkout fixture");
        checkout_value
            .as_object_mut()
            .expect("checkout object")
            .remove("gift_close");
        let checkout: ShiftCheckoutDoc =
            serde_json::from_value(checkout_value).expect("legacy checkout");
        assert!(checkout.gift_close.is_none());

        let mut z_value = serde_json::to_value(ZReportDoc::default()).expect("serialize Z fixture");
        let z_object = z_value.as_object_mut().expect("Z object");
        for field in [
            "gift_liability_cash_cents",
            "gift_ordinary_adjustment_cents",
            "gift_close_lines",
        ] {
            assert!(z_object.remove(field).is_some(), "{field} not serialized");
        }
        let z: ZReportDoc = serde_json::from_value(z_value).expect("legacy Z report");
        assert!(!z_report_has_gift_close(&z));
        assert!(z_report_gift_drawer_rows(&z, false).is_empty());

        let cfg = gift_close_text_cfg();
        let ordinary_checkout = sample_gift_checkout("cashier", None);
        let ordinary_z = ReceiptDocument::ZReport(sample_gift_z_report(false));
        for rendered in [
            escpos_text(&ordinary_checkout, &cfg),
            render_html(&ordinary_checkout, &cfg),
            escpos_text(&ordinary_z, &cfg),
            render_html(&ordinary_z, &cfg),
        ] {
            assert!(rendered.contains("Expected In Drawer"));
            // Currency is now part of every financial document's original
            // identity; the remaining labels belong only to gift closes.
            for key in GIFT_CLOSE_PRINT_KEYS
                .into_iter()
                .filter(|key| *key != "Currency")
            {
                assert!(!rendered.contains(key), "ordinary receipt shows {key:?}");
            }
            assert!(rendered.contains("Currency"));
            assert!(
                rendered.contains('€'),
                "ordinary financial receipt shows its original unit"
            );
        }
    }

    // ---------------------------------------------------------------------
    // Founder rules of 13/10/2026: Z and checkout slips print only what
    // happened and what the store's modules support, in the app language.
    // ---------------------------------------------------------------------

    /// Modern text slip: full paper width, so long labels stay on one line.
    fn slip_cfg(language: &str, currency_symbol: &str) -> LayoutConfig {
        LayoutConfig {
            template: ReceiptTemplate::Modern,
            classic_customer_render_mode: ClassicCustomerRenderMode::Text,
            language: language.to_string(),
            decimal_comma: language != "en",
            currency_symbol: currency_symbol.to_string(),
            footer_text: None,
            ..LayoutConfig::default()
        }
    }

    /// Cashier close: delivery with own drivers, expenses,
    /// refunds, cash drops, driver cash, an inherited driver and payouts.
    fn field_cashier_checkout() -> ShiftCheckoutDoc {
        ShiftCheckoutDoc {
            currency: Some("EUR".into()),
            shift_id: "SHIFT-FIELD".into(),
            role_type: "cashier".into(),
            staff_name: "Γιώργος".into(),
            terminal_name: "Ταμείο 1".into(),
            check_in: "2026-10-12T07:00:00Z".into(),
            check_out: "2026-10-12T19:00:00Z".into(),
            orders_count: 84,
            sales_amount: 1636.16,
            cash_sales: 905.40,
            card_sales: 730.76,
            opening_amount: 100.0,
            cash_refunds: 12.50,
            total_expenses: 35.0,
            cash_drops: 200.0,
            driver_cash_given: 60.0,
            driver_cash_returned: 410.30,
            transferred_staff_count: 1,
            transferred_staff_returns: 48.20,
            staff_payouts_total: 50.0,
            staff_payout_lines: vec![StaffPayoutLine {
                staff_name: "Νίκος".into(),
                role_type: "driver".into(),
                amount: 50.0,
            }],
            expense_lines: vec![ZReportExpenseEntry {
                reason: "Παγάκια".into(),
                amount: 35.0,
                ..ZReportExpenseEntry::default()
            }],
            expected_amount: Some(1166.40),
            closing_amount: Some(1165.0),
            variance_amount: Some(-1.40),
            tips_received: 6.50,
            ..ShiftCheckoutDoc::default()
        }
    }

    fn field_z_report() -> ZReportDoc {
        ZReportDoc {
            currency: Some("EUR".into()),
            report_id: "ZR-FIELD".into(),
            report_date: "2026-10-12".into(),
            generated_at: "2026-10-12T23:10:00Z".into(),
            shift_count: Some(3),
            terminal_name: "Ταμείο 1".into(),
            total_orders: 84,
            gross_sales: 1661.16,
            net_sales: 1636.16,
            cash_sales: 905.40,
            drawer_cash_sales: Some(495.10),
            card_sales: 730.76,
            delivery_module_enabled: Some(true),
            tables_module_enabled: Some(true),
            payment_coverage: Some(1636.16),
            refunds_total: 12.50,
            discounts_total: 12.50,
            voids_total: 0.0,
            expenses_total: 35.0,
            tips_total: 6.50,
            opening_cash: 100.0,
            expected_cash: 1166.40,
            closing_cash: 1165.0,
            cash_variance: -1.40,
            cash_drops: 200.0,
            driver_cash_given: 60.0,
            driver_cash_returned: 410.30,
            staff_payments_total: 50.0,
            dine_in_orders: 10,
            dine_in_sales: 180.0,
            takeaway_orders: 30,
            takeaway_sales: 520.0,
            delivery_orders: 44,
            delivery_sales: 936.16,
            expense_lines: vec![ZReportExpenseEntry {
                reason: "Παγάκια".into(),
                amount: 35.0,
                ..ZReportExpenseEntry::default()
            }],
            staff_payment_lines: vec![ZReportStaffPaymentEntry {
                staff_name: "Νίκος".into(),
                role: "driver".into(),
                amount: 50.0,
                ..ZReportStaffPaymentEntry::default()
            }],
            staff_reports: vec![
                ZReportStaffEntry {
                    name: "Γιώργος".into(),
                    role: "cashier".into(),
                    order_count: 40,
                    cash_amount: 495.10,
                    card_amount: 204.90,
                    total_amount: 700.0,
                    opening_cash: 100.0,
                    ..ZReportStaffEntry::default()
                },
                ZReportStaffEntry {
                    name: "Νίκος".into(),
                    role: "driver".into(),
                    order_count: 44,
                    cash_amount: 410.30,
                    card_amount: 525.86,
                    total_amount: 936.16,
                    opening_cash: 20.0,
                    staff_payment: 50.0,
                    tips_received: 6.50,
                    ..ZReportStaffEntry::default()
                },
            ],
            ..ZReportDoc::default()
        }
    }

    /// Cashier close (Switzerland, CHF, no VAT): cash only, no
    /// tables, no delivery, an enabled but unused TWINT, nothing else moved.
    fn lpp_cashier_checkout() -> ShiftCheckoutDoc {
        ShiftCheckoutDoc {
            currency: Some("CHF".into()),
            shift_id: "SHIFT-LPP".into(),
            role_type: "cashier".into(),
            staff_name: "Camille".into(),
            terminal_name: "Caisse".into(),
            check_in: "2026-10-12T07:00:00Z".into(),
            check_out: "2026-10-12T17:00:00Z".into(),
            orders_count: 23,
            sales_amount: 412.50,
            cash_sales: 412.50,
            opening_amount: 150.0,
            expected_amount: Some(562.50),
            closing_amount: Some(562.50),
            variance_amount: Some(0.0),
            ..ShiftCheckoutDoc::default()
        }
    }

    fn lpp_z_report() -> ZReportDoc {
        ZReportDoc {
            currency: Some("CHF".into()),
            report_id: "ZR-LPP".into(),
            report_date: "2026-10-12".into(),
            generated_at: "2026-10-12T17:30:00Z".into(),
            shift_count: Some(1),
            terminal_name: "Caisse".into(),
            total_orders: 23,
            gross_sales: 412.50,
            net_sales: 412.50,
            cash_sales: 412.50,
            drawer_cash_sales: Some(412.50),
            twint_plugin_enabled: Some(true),
            delivery_module_enabled: Some(false),
            tables_module_enabled: Some(false),
            payment_coverage: Some(412.50),
            opening_cash: 150.0,
            expected_cash: 562.50,
            closing_cash: 562.50,
            takeaway_orders: 23,
            takeaway_sales: 412.50,
            staff_reports: vec![ZReportStaffEntry {
                name: "Camille".into(),
                role: "cashier".into(),
                order_count: 23,
                cash_amount: 412.50,
                total_amount: 412.50,
                opening_cash: 150.0,
                ..ZReportStaffEntry::default()
            }],
            ..ZReportDoc::default()
        }
    }

    fn html_and_text(doc: &ReceiptDocument, cfg: &LayoutConfig) -> [String; 2] {
        [render_html(doc, cfg), escpos_text(doc, cfg)]
    }

    #[test]
    fn rule10_staff_prints_collections_and_keeps_legacy_section() {
        let mut z = lpp_z_report();
        let cfg = slip_cfg("en", "€");
        let legacy = render_html(&ReceiptDocument::ZReport(z.clone()), &cfg);
        let section = legacy
            .split("<strong>Camille (Cashier)</strong>")
            .nth(1)
            .unwrap();
        assert!(section.starts_with("</div><div class=\"line\"><span>Orders</span><span>23</span></div><div class=\"line\"><span>Cash</span><span>412.50</span></div><div class=\"line\"><strong>TOTAL</strong><strong>412.50</strong></div>"), "{section}");
        let mut staff = serde_json::to_value(&z.staff_reports[0]).unwrap();
        staff["netCollections"] = serde_json::json!({"version":1,"total":50,"totalCents":5000,
            "received":60,"receivedCents":6000,"refunded":10,"refundedCents":1000,
            "tips":5,"tipsCents":500,"paymentCount":1,"refundCount":1,
            "tenders":[{"tender":"card","received":60,"receivedCents":6000,"refunded":0,"refundedCents":0,"kept":60,"keptCents":6000},
            {"tender":"cash","received":0,"receivedCents":0,"refunded":10,"refundedCents":1000,"kept":-10,"keptCents":-1000}]});
        z.staff_reports[0] = serde_json::from_value(staff).unwrap();
        for output in html_and_text(&ReceiptDocument::ZReport(z), &cfg) {
            let section = output.split("Camille").nth(1).unwrap();
            let section = section.split("CASH DRAWER").next().unwrap();
            for label in ["Net collections", "Card", "Refunds", "of which tips"] {
                assert!(section.contains(label), "{label}: {section}");
            }
            assert!(section.contains("-10.00"), "{section}");
            assert!(
                !section.contains("<span>Cash</span>"),
                "zero cash takings: {section}"
            );
        }
    }

    #[test]
    fn print_money_is_judged_at_cent_precision() {
        assert!(!has_print_money(0.0));
        assert!(!has_print_money(-0.0));
        assert!(!has_print_money(0.004));
        assert!(!has_print_money(f64::NAN));
        assert!(has_print_money(0.01));
        assert!(has_print_money(-2.5));
    }

    #[test]
    fn field_like_checkout_keeps_every_line_that_moved_money() {
        let cfg = slip_cfg("en", "€");
        let doc = ReceiptDocument::ShiftCheckout(field_cashier_checkout());
        for output in html_and_text(&doc, &cfg) {
            for present in [
                "Orders",
                "Sales",
                "Cash Sales",
                "Card Sales",
                "Opening",
                "Refunds",
                "Expenses",
                "Cash Drops",
                "Driver Given",
                "Driver Returned",
                "Transferred Staff",
                "Transferred Staff Returns",
                "Staff Payouts",
                "STAFF PAYOUTS",
                "Expected",
                "Counted Cash",
                "Variance",
                "Expected In Drawer",
                "Tips Received",
                "Total Expenses",
            ] {
                assert!(
                    output.contains(present),
                    "missing {present:?} in:\n{output}"
                );
            }
        }
        let rows = shift_checkout_summary_rows(&field_cashier_checkout());
        assert_eq!(rows.len(), 13, "{rows:?}");
    }

    #[test]
    fn rule10_checkout_prints_collections_in_each_language() {
        let mut value = serde_json::to_value(field_cashier_checkout()).unwrap();
        value["netCollections"] = serde_json::json!({"version":1,"total":35.0,"totalCents":3500,
            "received":45.0,"receivedCents":4500,"refunded":10.0,"refundedCents":1000,
            "tips":5.0,"tipsCents":500,"paymentCount":1,"refundCount":1,
            "tenders":[{"tender":"cash","received":45.0,"receivedCents":4500,"refunded":10.0,"refundedCents":1000,"kept":35.0,"keptCents":3500}]});
        let checkout: ShiftCheckoutDoc = serde_json::from_value(value).unwrap();
        for (lang, label, tips) in [
            ("en", "Net collections", "of which tips"),
            ("el", "Καθαρές εισπράξεις", "εκ των οποίων φιλοδωρήματα"),
            ("de", "Nettoeinnahmen", "davon Trinkgeld"),
            ("fr", "Encaissements nets", "dont pourboires"),
            ("it", "Incassi netti", "di cui mance"),
            ("sq", "Arkëtime neto", "nga të cilat bakshishe"),
        ] {
            let doc = ReceiptDocument::ShiftCheckout(checkout.clone());
            let cfg = slip_cfg(lang, "€");
            let html = render_html(&doc, &cfg);
            assert!(html.contains(label), "missing {label}");
            assert!(html.contains(tips), "missing {tips}");
            assert_eq!(receipt_label(lang, "Net collections"), label);
            assert_eq!(receipt_label(lang, "of which tips"), tips);
            if lang != "el" {
                let text = escpos_text(&doc, &cfg);
                assert!(
                    text.contains(&label.replace('ë', "e")),
                    "missing text label for {lang}"
                );
                assert!(
                    text.contains(&tips.replace('ë', "e")),
                    "missing text tips for {lang}"
                );
            }
        }
    }

    #[test]
    fn rule10_tender_lines_show_takings_and_refunds_once() {
        let mut value = serde_json::to_value(field_cashier_checkout()).unwrap();
        value["netCollections"] = serde_json::json!({"version":1,"total":50.0,"totalCents":5000,
            "received":60.0,"receivedCents":6000,"refunded":10.0,"refundedCents":1000,
            "tips":0.0,"tipsCents":0,"paymentCount":1,"refundCount":1,
            "tenders":[
                {"tender":"card","received":60.0,"receivedCents":6000,"refunded":0.0,"refundedCents":0,"kept":60.0,"keptCents":6000},
                {"tender":"cash","received":0.0,"receivedCents":0,"refunded":10.0,"refundedCents":1000,"kept":-10.0,"keptCents":-1000}]});
        let checkout: ShiftCheckoutDoc = serde_json::from_value(value).unwrap();
        let rows: Vec<(&str, f64)> = shift_net_collections_rows(&checkout)
            .into_iter()
            .map(|row| {
                let amount = match row.value {
                    CheckoutValue::Money(amount) => amount,
                    CheckoutValue::Out(amount) => -amount,
                    _ => f64::NAN,
                };
                (row.label_key, amount)
            })
            .collect();
        // Card 60 - refunds 10 = 50: the cash refund is not repeated as a cash line.
        assert_eq!(
            rows,
            vec![
                ("Net collections", 50.0),
                ("Card", 60.0),
                ("Refunds", -10.0)
            ]
        );
    }

    #[test]
    fn rule7_legacy_z_print_bytes_stay_pinned() {
        // The pins hold the Z's printed times, so the store's clock is fixed
        // here: without it the device's own zone prints them, and a UTC CI
        // runner printed 23:10 where the pin holds 01:10 (PR #433, 11/11/2026).
        let cfg = LayoutConfig {
            store_time_zone: Some(chrono_tz::Europe::Zurich),
            ..slip_cfg("en", "\u{20ac}")
        };
        let doc = ReceiptDocument::ZReport(field_z_report());
        for (output, expected) in html_and_text(&doc, &cfg)
            .into_iter()
            .zip([663249445865836678u64, 4224645614056463664])
        {
            assert!(output.contains("13/10/2026 01:10"));
            let hash = output.bytes().fold(14695981039346656037u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(1099511628211)
            });
            assert_eq!(hash, expected);
            assert!(!output.contains(" / Received"));
        }
    }

    #[test]
    fn field_like_z_keeps_drivers_delivery_and_expenses() {
        let cfg = slip_cfg("en", "€");
        let doc = ReceiptDocument::ZReport(field_z_report());
        for output in html_and_text(&doc, &cfg) {
            for present in [
                "Dine-in (10)",
                "Takeaway (30)",
                "Delivery (44)",
                "Discounts",
                "Refunds",
                "Tips",
                "EXPENSES",
                "STAFF PAYMENT",
                "Total Expenses",
                "STAFF",
                "(Driver)",
                "Payout",
                "Till Cash Sales",
                "Net Driver Cash",
                "All Cash Out",
                "Expected In Drawer",
                "Counted Cash",
                "Variance",
                "Collected",
            ] {
                assert!(
                    output.contains(present),
                    "missing {present:?} in:\n{output}"
                );
            }
        }
        let z = field_z_report();
        assert_eq!(
            z_report_payment_rows(&z),
            vec![("Cash", 905.40), ("Card", 730.76)]
        );
        assert_eq!(z_report_order_type_rows(&z).len(), 3);
    }

    #[test]
    fn lpp_like_checkout_prints_none_of_the_zero_or_inapplicable_lines() {
        let cfg = slip_cfg("fr", "CHF");
        let doc = ReceiptDocument::ShiftCheckout(lpp_cashier_checkout());
        for output in html_and_text(&doc, &cfg) {
            for absent in [
                "Carte",
                "Remboursements",
                "Depenses",
                "depenses",
                "Sorties especes",
                "Donne au livreur",
                "Rendu par livreur",
                "Personnel transfere",
                "Retours du personnel transfere",
                "Decaissements",
                "DECAISSEMENTS",
                "Pourboires",
                "Livraison",
                "TVA",
                "N/A",
                "CASHIER",
                "CHECKOUT",
            ] {
                assert!(
                    !output.contains(absent),
                    "unexpected {absent:?} in:\n{output}"
                );
            }
            for present in [
                "TURE DE SERVICE", // CLÔTURE in HTML/raster, CLOTURE on text code pages
                "Caissier",
                "Commandes",
                "Ventes",
                "Ventes especes",
                "Ouverture",
                "Attendu",
                "Especes comptees",
                "Ecart",
                "Attendu en caisse",
            ] {
                assert!(
                    output.contains(present),
                    "missing {present:?} in:\n{output}"
                );
            }
        }
        // The core lines only: orders, sales, cash sales, opening float.
        let rows = shift_checkout_summary_rows(&lpp_cashier_checkout());
        assert_eq!(
            rows.iter().map(|row| row.label_key).collect::<Vec<_>>(),
            vec!["Orders", "Sales", "Cash Sales", "Opening"]
        );
        // The variance is core and stays even at zero.
        assert_eq!(
            shift_checkout_drawer_rows(&lpp_cashier_checkout())
                .iter()
                .map(|row| row.label_key)
                .collect::<Vec<_>>(),
            vec!["Expected", "Counted Cash", "Variance"]
        );
    }

    #[test]
    fn lpp_like_z_prints_none_of_the_zero_or_inapplicable_lines() {
        let cfg = slip_cfg("fr", "CHF");
        let doc = ReceiptDocument::ZReport(lpp_z_report());
        for output in html_and_text(&doc, &cfg) {
            for absent in [
                "Sur place",
                "Livraison",
                "LIVRAISON",
                "Carte",
                "TWINT",
                "Remises",
                "Remboursements",
                "Annulations",
                "Pourboires",
                "DEPENSES",
                "Depenses",
                "PAIEMENT DU PERSONNEL",
                "Especes livreurs nettes",
                "Toutes sorties especes",
                "Livreur",
                "PLATEFORMES",
                "TVA",
            ] {
                assert!(
                    !output.contains(absent),
                    "unexpected {absent:?} in:\n{output}"
                );
            }
            for present in [
                "RAPPORT Z",
                "Commandes",
                "Brut",
                "Net",
                "Especes",
                "A emporter (23)",
                "CAISSE",
                "Ouverture",
                "Ventes especes caisse",
                "Attendu en caisse",
                "Especes comptees",
                "Ecart",
                "PERSONNEL",
                "Camille (Caissier)",
                "Encaiss",
            ] {
                assert!(
                    output.contains(present),
                    "missing {present:?} in:\n{output}"
                );
            }
        }
        let z = lpp_z_report();
        assert_eq!(z_report_payment_rows(&z), vec![("Cash", 412.50)]);
        assert_eq!(z_report_order_type_rows(&z), vec![("Takeaway", 23, 412.50)]);
        assert_eq!(
            z_report_drawer_equation_rows(&z)
                .iter()
                .map(|row| row.label_key)
                .collect::<Vec<_>>(),
            vec!["Opening", "Till Cash Sales"]
        );
    }

    /// «Υπηρεσίες» (founder 29/11/2026): its own printed Z line in every receipt language, only on a day with
    /// service sales, and the slip names the sale as one.
    #[test]
    fn service_sales_print_their_own_z_line_and_slip_caption() {
        for (lang, word) in [
            ("en", "Services"),
            ("el", "Υπηρεσίες"),
            ("de", "Dienstleistungen"),
            ("fr", "Prestations"),
            ("it", "Servizi"),
            ("sq", "Shërbime"),
        ] {
            let mut doc = lpp_z_report();
            doc.hotel_report = serde_json::json!({"sales":{"serviceOrders":2,"serviceSales":55.0}});
            assert!(z_report_order_type_rows(&doc).contains(&("Services", 2, 55.0)));
            assert!(z_report_print_comparable_lines(&doc).contains(&("orderTypes.services", 5500)));
            // The slip in the store's language; the thermal text encodes Greek for the printer, so it is read in
            // English there.
            let html = render_html(
                &ReceiptDocument::ZReport(doc.clone()),
                &slip_cfg(lang, "EUR"),
            );
            assert!(
                html.contains(&format!("{word} (2)")),
                "{lang}: missing {word}"
            );
            if lang == "en" {
                assert!(
                    escpos_text(&ReceiptDocument::ZReport(doc), &slip_cfg(lang, "EUR"))
                        .contains("Services (2)")
                );
            }
        }
        let mut empty = lpp_z_report();
        empty.hotel_report = serde_json::json!({"sales":{"serviceOrders":0,"serviceSales":0}});
        assert!(z_report_order_type_rows(&empty)
            .iter()
            .all(|(label, _, _)| *label != "Services"));
        assert_eq!(translate_order_type("el", "service"), "ΥΠΗΡΕΣΙΕΣ");
        assert_eq!(translate_order_type("en", "service"), "SERVICES");
        assert_eq!(translate_order_type("de", "service"), "DIENSTLEISTUNGEN");
    }

    #[test]
    fn hotel_z_money_rows_survive_missing_disabled_or_enabled_module_flags() {
        for presentation in [
            serde_json::json!({}),
            serde_json::json!({"guestBillingModuleEnabled":false,"roomsModuleEnabled":false,"driveThroughModuleEnabled":false}),
            serde_json::json!({"guestBillingModuleEnabled":true,"roomsModuleEnabled":true,"driveThroughModuleEnabled":true}),
        ] {
            for sign in [1.0, -1.0] {
                let mut doc = lpp_z_report();
                doc.hotel_report = serde_json::json!({"presentation":presentation,
                    "hotel":{"chargedToRoom":50.0*sign,"roomChargesCollected":30.0*sign,"accommodationTax":5.0*sign},
                    "sales":{"roomServiceOrders":1,"roomServiceSales":30.0*sign,"driveThroughOrders":2,"driveThroughSales":20.0*sign}});
                let types = z_report_order_type_rows(&doc);
                assert!(types.contains(&("Room service", 1, 30.0 * sign)));
                assert!(types.contains(&("Drive-through", 2, 20.0 * sign)));
                let payments = z_report_payment_rows(&doc);
                for row in [
                    ("Charged to room", 50.0 * sign),
                    ("Room charges collected", 30.0 * sign),
                    ("Accommodation tax", 5.0 * sign),
                ] {
                    assert!(payments.contains(&row));
                }
                for output in html_and_text(&ReceiptDocument::ZReport(doc), &slip_cfg("en", "CHF"))
                {
                    for label in [
                        "Room service",
                        "Drive-through",
                        "Charged to room",
                        "Room charges collected",
                        "Accommodation tax",
                    ] {
                        assert!(output.contains(label), "missing {label}");
                    }
                }
            }
            let mut empty = lpp_z_report();
            empty.hotel_report = serde_json::json!({"presentation":presentation,
                "hotel":{"chargedToRoom":0,"roomChargesCollected":0,"accommodationTax":0},
                "sales":{"roomServiceOrders":1,"roomServiceSales":0,"driveThroughOrders":2,"driveThroughSales":0}});
            assert!(z_report_order_type_rows(&empty)
                .iter()
                .all(|(label, _, _)| !["Room service", "Drive-through"].contains(label)));
            assert!(z_report_payment_rows(&empty).iter().all(|(label, _)| ![
                "Charged to room",
                "Room charges collected",
                "Accommodation tax"
            ]
            .contains(label)));
        }
    }

    #[test]
    fn raster_slips_leave_out_zero_lines_but_not_moved_money() {
        let cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..slip_cfg("fr", "CHF")
        };
        let height = |doc: ReceiptDocument| {
            render_classic_non_customer_raster_exact_ttf(&doc, &cfg)
                .expect("raster render")
                .height()
        };
        // Float noise below one cent prints nothing.
        let mut noisy = lpp_cashier_checkout();
        noisy.cash_refunds = 0.001;
        noisy.total_expenses = 0.004;
        noisy.tips_received = 0.002;
        assert_eq!(
            height(ReceiptDocument::ShiftCheckout(noisy)),
            height(ReceiptDocument::ShiftCheckout(lpp_cashier_checkout()))
        );
        let mut refunded = lpp_cashier_checkout();
        refunded.cash_refunds = 5.0;
        assert!(
            height(ReceiptDocument::ShiftCheckout(refunded))
                > height(ReceiptDocument::ShiftCheckout(lpp_cashier_checkout()))
        );

        let mut noisy_z = lpp_z_report();
        noisy_z.discounts_total = 0.001;
        noisy_z.card_sales = 0.004;
        assert_eq!(
            height(ReceiptDocument::ZReport(noisy_z)),
            height(ReceiptDocument::ZReport(lpp_z_report()))
        );
        // A dine-in sale without the tables module is still money: it prints.
        let mut dine_in = lpp_z_report();
        dine_in.dine_in_orders = 2;
        dine_in.dine_in_sales = 24.0;
        assert!(z_report_order_type_rows(&dine_in)
            .iter()
            .any(|(label, _, _)| *label == "Dine-in"));
        assert!(
            height(ReceiptDocument::ZReport(dine_in))
                > height(ReceiptDocument::ZReport(lpp_z_report()))
        );
        // ...but empty dine-in orders without the module do not.
        let mut empty_dine_in = lpp_z_report();
        empty_dine_in.dine_in_orders = 1;
        assert!(z_report_order_type_rows(&empty_dine_in)
            .iter()
            .all(|(label, _, _)| *label != "Dine-in"));
        // Legacy reports without the flag keep the old dine-in behaviour.
        empty_dine_in.tables_module_enabled = None;
        assert!(z_report_order_type_rows(&empty_dine_in)
            .iter()
            .any(|(label, _, _)| *label == "Dine-in"));
    }

    /// One Net on both apps (founder, 14/10/2026), as Android: the printed Z reads Gross
    /// (before discounts) - discounts - refunds - voids = Net, VAT included, then the VAT
    /// the slips printed as "Of which VAT", on every render (HTML, ESC/POS text, raster),
    /// and no VAT line at zero (founder, 13/10/2026).
    #[test]
    fn z_prints_gross_less_deductions_as_net_then_the_slips_vat() {
        let mut taxed = field_z_report();
        taxed.tax_total = 7.34;
        let cfg = slip_cfg("en", "€");
        for output in html_and_text(&ReceiptDocument::ZReport(taxed.clone()), &cfg) {
            let at = |label: &str| {
                output.find(label).unwrap_or_else(|| {
                    panic!(
                        "{label} line in:
{output}"
                    )
                })
            };
            let order = [
                at("Gross"),
                at("Discounts"),
                at("Refunds"),
                at("Net"),
                at("Of which VAT"),
            ];
            assert!(
                order.windows(2).all(|pair| pair[0] < pair[1]),
                "Gross, Discounts, Refunds, Net, Of which VAT:
{output}"
            );
            // The deductions read as outflows, the VAT as recorded.
            assert!(line_with(&output, "Discounts").contains("-"), "{output}");
            assert!(line_with(&output, "Refunds").contains("-"), "{output}");
            assert!(
                line_with(&output, "Of which VAT").contains("7.34"),
                "{output}"
            );
            assert!(
                !output.contains("Tax"),
                "the Z prints no bare Tax line:
{output}"
            );
        }
        for output in html_and_text(&ReceiptDocument::ZReport(field_z_report()), &cfg) {
            assert!(
                !output.contains("Of which VAT") && !output.contains("Tax"),
                "unexpected VAT line in:
{output}"
            );
        }
        // In the app language.
        let greek = render_html(
            &ReceiptDocument::ZReport(taxed.clone()),
            &slip_cfg("el", "€"),
        );
        assert!(
            greek.contains(receipt_label("el", "Of which VAT")),
            "{greek}"
        );

        let raster_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..slip_cfg("en", "€")
        };
        let height = |doc: ZReportDoc| {
            render_classic_non_customer_raster_exact_ttf(
                &ReceiptDocument::ZReport(doc),
                &raster_cfg,
            )
            .expect("raster render")
            .height()
        };
        assert!(height(taxed) > height(field_z_report()));
        let mut noise = field_z_report();
        noise.tax_total = 0.004;
        assert_eq!(height(noise), height(field_z_report()));
    }

    #[test]
    fn z_prints_discarded_corrections_as_information_in_all_six_languages() {
        for lang in ["en", "el", "de", "fr", "it", "sq"] {
            let cfg = slip_cfg(lang, "EUR");
            let mut z = field_z_report();
            let original_total = z.net_sales;
            z.discarded_corrections = vec![
                serde_json::json!({"orderNumber":"00055","action":"collect",
                "method":"card","amountCents":190,"actorName":"Maria","at":"2026-11-03T10:00:00Z"}),
            ];
            let html = render_html(&ReceiptDocument::ZReport(z.clone()), &cfg);
            assert!(
                html.contains(receipt_label(lang, "Discarded corrections without money")),
                "{html}"
            );
            for output in html_and_text(&ReceiptDocument::ZReport(z.clone()), &cfg) {
                assert!(
                    output.contains("00055") && output.contains("Maria"),
                    "{output}"
                );
                assert!(
                    output.contains("1.90") || output.contains("1,90"),
                    "{output}"
                );
            }
            assert_eq!(z.net_sales, original_total);
            let raster = LayoutConfig {
                template: ReceiptTemplate::Classic,
                classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
                ..cfg
            };
            let height = |doc| {
                render_classic_non_customer_raster_exact_ttf(
                    &ReceiptDocument::ZReport(doc),
                    &raster,
                )
                .unwrap()
                .height()
            };
            assert!(height(z) > height(field_z_report()));
        }
    }

    fn z_with_phone_shifts() -> ZReportDoc {
        let mut z = field_z_report();
        z.phone_shifts = vec![
            ZReportPhoneShiftEntry {
                name: "Maria".into(),
                role: "waiter".into(),
                phone: "Phone 1".into(),
                check_in: Some("2026-10-12T09:00:00Z".into()),
                check_out: Some("2026-10-12T17:00:00Z".into()),
                order_count: Some(6),
                sales_total: Some(97.40),
                cash_sales: Some(42.50),
                card_sales: Some(54.90),
                counted_cash: Some(40.00),
                expected_cash: Some(42.50),
                cash_variance: Some(-2.50),
                handover: "pending".into(),
                kept_tips: None,
            },
            ZReportPhoneShiftEntry {
                name: "Eleni".into(),
                role: "driver".into(),
                phone: "Phone 2".into(),
                order_count: Some(0),
                sales_total: Some(0.0),
                card_sales: Some(0.0),
                handover: "none".into(),
                ..ZReportPhoneShiftEntry::default()
            },
        ];
        z
    }

    #[test]
    fn wt_print_checkout_and_z_use_frozen_waiter_tips() {
        let wire: serde_json::Value = serde_json::from_str(include_str!(
            "../../../shared/pos/waiter-tips/__fixtures__/waiter-tips-wire.json"
        ))
        .unwrap();
        let tips = crate::kept_tips::Snapshot::read_wire(&wire["keptTips"]["valid"][0]).unwrap();
        let cfg = slip_cfg("en", "CHF");
        let checkout = ShiftCheckoutDoc {
            role_type: "server".into(),
            expected_amount: Some(-3.0),
            closing_amount: Some(-3.0),
            waiter_kept_tips: Some(tips.clone()),
            ..ShiftCheckoutDoc::default()
        };
        for output in html_and_text(&ReceiptDocument::ShiftCheckout(checkout), &cfg) {
            assert!(output.contains("T1"));
            assert!(output.contains("T2"));
            assert!(output.contains("Tips kept"));
            assert!(output.contains("Drawer payout"));
        }
        let mut z = field_z_report();
        z.staff_reports = vec![ZReportStaffEntry {
            role: "server".into(),
            name: "Local waiter".into(),
            waiter_kept_tips: Some(tips.clone()),
            ..ZReportStaffEntry::default()
        }];
        z.phone_shifts = vec![ZReportPhoneShiftEntry {
            role: "server".into(),
            name: "Phone waiter".into(),
            kept_tips: Some(tips),
            ..ZReportPhoneShiftEntry::default()
        }];
        for output in html_and_text(&ReceiptDocument::ZReport(z), &cfg) {
            assert_eq!(output.matches("Tips kept").count(), 2);
            assert_eq!(output.matches("Drawer payout").count(), 2);
        }
    }

    #[test]
    fn repair_money_recognition_is_printed_on_the_checked_day_only() {
        let cfg = slip_cfg("en", "CHF");
        let mut source = serde_json::to_value(field_z_report()).unwrap();
        for count in [0, 1] {
            source["repair_checked_count"] = serde_json::json!(count);
            let doc = ReceiptDocument::ZReport(serde_json::from_value(source.clone()).unwrap());
            for text in html_and_text(&doc, &cfg) {
                assert_eq!(
                    text.split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .matches("Repair payments checked by hand")
                        .count(),
                    count
                );
            }
        }
    }

    #[test]
    fn late_orders_print_only_when_present() {
        let mut source = serde_json::to_value(field_z_report()).unwrap();
        source["late_orders"] = serde_json::json!({"count":2,"cash":7.5,"card":3.25});
        source["currency"] = serde_json::json!("CHF");
        let doc = ReceiptDocument::ZReport(serde_json::from_value(source).unwrap());
        for text in html_and_text(&doc, &slip_cfg("en", "CHF")) {
            assert!(text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("Orders that arrived after the day was closed"));
            assert!(text.contains("7.50") && text.contains("3.25"));
        }
    }

    #[test]
    fn z_staff_tips_print_in_each_app_language_and_only_with_money() {
        for (lang, label) in [
            ("en", "TIPS BY STAFF"),
            ("el", "ΦΙΛΟΔΩΡΗΜΑΤΑ ΑΝΑ ΥΠΑΛΛΗΛΟ"),
            ("de", "TRINKGELD PRO MITARBEITER"),
            ("fr", "POURBOIRES PAR EMPLOYÉ"),
            ("it", "MANCE PER DIPENDENTE"),
            ("sq", "BAKSHISHE SIPAS STAFIT"),
        ] {
            let cfg = slip_cfg(lang, "CHF");
            let mut z = field_z_report();
            z.currency = Some("CHF".into());
            z.staff_tips = vec![
                ZReportStaffTipEntry {
                    staff_id: "stylist".into(),
                    staff_name: "Maria".into(),
                    amount: 12.34,
                },
                ZReportStaffTipEntry {
                    staff_id: "zero".into(),
                    staff_name: "Zero stylist".into(),
                    amount: 0.0,
                },
            ];
            assert_eq!(receipt_label(lang, "TIPS BY STAFF"), label);
            assert!(render_html(&ReceiptDocument::ZReport(z.clone()), &cfg).contains(label));
            // Text printer bytes use their configured code page, not UTF-8.
            // Names and amounts here are ASCII on both HTML and ESC/POS.
            for output in html_and_text(&ReceiptDocument::ZReport(z.clone()), &cfg) {
                if lang == "en" {
                    assert!(output.contains(label));
                }
                assert!(output.contains("Maria"));
                assert!(output.contains("12.34") || output.contains("12,34"));
                assert!(!output.contains("Zero stylist"));
                assert!(!output.contains('€'));
            }
            z.staff_tips[0].amount = 0.0;
            for output in html_and_text(&ReceiptDocument::ZReport(z), &cfg) {
                assert!(!output.contains(label));
                assert!(!output.contains("Maria"));
            }
        }
    }

    /// Founder rule 13/10/2026 (phones hand over to the Main): the Z staff
    /// section prints the unit's phone shifts after the local staff, each
    /// with its phone, orders, the money it took, its count and its handover
    /// state, in the app language, on every render. A Z without phone shifts
    /// prints exactly as before.
    #[test]
    fn z_prints_the_phone_shifts_after_the_local_staff() {
        let cfg = slip_cfg("en", "€");
        for output in html_and_text(&ReceiptDocument::ZReport(z_with_phone_shifts()), &cfg) {
            let at = |label: &str| {
                output
                    .find(label)
                    .unwrap_or_else(|| panic!("missing {label:?} in:\n{output}"))
            };
            assert!(at("STAFF") < at("PHONE SHIFTS"));
            assert!(at("PHONE SHIFTS") < at("Maria (") && at("Maria (") < at("Eleni ("));
            assert!(at("Eleni (") < at("EXPENSES"));
            let maria = slice_between(&output, "Maria (", "Eleni (");
            for present in [
                "Phone 1",
                "6",
                "97.40",
                "42.50",
                "54.90",
                "Counted Cash",
                "40.00",
                "Expected",
                "Variance",
                "-",
                "2.50",
                "To receive",
            ] {
                assert!(maria.contains(present), "missing {present:?} in:\n{maria}");
            }
            let eleni = slice_between(&output, "Eleni (", "EXPENSES");
            assert!(
                eleni.contains("Phone 2") && eleni.contains("Nothing to hand over"),
                "{eleni}"
            );
            for absent in [
                "Orders",
                "Sales",
                "Card",
                "Counted Cash",
                "Expected",
                "Variance",
            ] {
                assert!(
                    !eleni.contains(absent),
                    "no zero line prints: {absent:?} in:\n{eleni}"
                );
            }
            assert!(
                line_with(maria, "Variance").contains("-2.50"),
                "signed short: {output}"
            );
        }

        // Cash was expected and none was counted: the counted 0.00 prints, so
        // the shortfall shows, with the signed variance.
        let mut short = field_z_report();
        short.phone_shifts = vec![ZReportPhoneShiftEntry {
            name: "Kostas".into(),
            role: "driver".into(),
            phone: "Phone 3".into(),
            counted_cash: Some(0.0),
            expected_cash: Some(30.0),
            cash_variance: Some(-30.0),
            handover: "not_counted".into(),
            ..ZReportPhoneShiftEntry::default()
        }];
        for output in html_and_text(&ReceiptDocument::ZReport(short), &cfg) {
            let kostas = slice_between(&output, "Kostas (", "EXPENSES");
            assert!(
                line_with(kostas, "Counted Cash").contains("0.00"),
                "{kostas}"
            );
            assert!(line_with(kostas, "Expected").contains("30.00"), "{kostas}");
            assert!(line_with(kostas, "Variance").contains("-30.00"), "{kostas}");
            assert!(
                kostas.contains("--:-- - --:--"),
                "the time range prints: {kostas}"
            );
        }
        for output in html_and_text(&ReceiptDocument::ZReport(field_z_report()), &cfg) {
            assert!(!output.contains("PHONE SHIFTS"), "{output}");
        }

        let greek = render_html(
            &ReceiptDocument::ZReport(z_with_phone_shifts()),
            &slip_cfg("el", "€"),
        );
        for label in [
            "PHONE SHIFTS",
            "Mobile",
            "Handover",
            "To receive",
            "Nothing to hand over",
        ] {
            assert!(
                greek.contains(receipt_label("el", label)),
                "{label} in:\n{greek}"
            );
        }

        let raster_cfg = LayoutConfig {
            template: ReceiptTemplate::Classic,
            classic_customer_render_mode: ClassicCustomerRenderMode::RasterExact,
            ..slip_cfg("en", "€")
        };
        let height = |doc: ZReportDoc| {
            render_classic_non_customer_raster_exact_ttf(
                &ReceiptDocument::ZReport(doc),
                &raster_cfg,
            )
            .expect("raster render")
            .height()
        };
        assert!(height(z_with_phone_shifts()) > height(field_z_report()));
    }

    #[test]
    fn phone_shift_print_labels_are_translated_for_every_receipt_language() {
        let keys = [
            "PHONE SHIFTS",
            "Mobile",
            "Handover",
            "Handed over",
            "To receive",
            "Nothing to hand over",
            "Not counted",
        ];
        for lang in ["el", "de", "fr", "it", "sq"] {
            for key in keys {
                let translated = receipt_label(lang, key);
                assert!(!translated.trim().is_empty(), "{lang}: {key} is empty");
                assert_ne!(translated, key, "{lang}: {key} is untranslated");
            }
        }
        assert_eq!(
            z_report_phone_handover_label("el", "received"),
            "Παραδόθηκε"
        );
        assert_eq!(z_report_phone_handover_label("en", "pending"), "To receive");
        assert_eq!(
            z_report_phone_handover_label("en", "not_counted"),
            "Not counted"
        );
        assert_eq!(
            z_report_phone_handover_label("en", "unknown"),
            "Not counted"
        );
    }

    #[test]
    fn driver_checkout_omits_zero_card_tips_and_expenses_but_keeps_the_return() {
        let doc = ShiftCheckoutDoc {
            role_type: "driver".into(),
            staff_name: "Luc".into(),
            opening_amount: 20.0,
            driver_collections: driver_collections(5, &[("cash", 5, 8400)]),
            amount_to_return: 104.0,
            closing_amount: Some(104.0),
            ..ShiftCheckoutDoc::default()
        };
        let keys = driver_slip_rows(&doc)
            .iter()
            .map(|row| row.label_key)
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                "DELIVERIES",
                "Cash",
                "Starting Amount",
                "Return",
                "Actual Returned",
                "Variance"
            ]
        );
    }

    /// Every label the checkout and Z slips can print, by key.
    const CHECKOUT_AND_Z_PRINT_KEYS: &[&str] = &[
        "SHIFT CHECKOUT",
        "Of which VAT",
        "Role",
        "Staff",
        "Check-in",
        "Check-out",
        "Currency",
        "Terminal",
        "Starting Amount",
        "Card",
        "Card Online",
        "Cash",
        "Expenses",
        "Expense",
        "Tips Received",
        "Tips kept",
        "Canceled/Refunded",
        "Return",
        "Drawer payout",
        "Actual Returned",
        "Variance",
        "DRIVER DELIVERIES",
        "DELIVERIES",
        "DELIVERY",
        "Orders",
        "Sales",
        "Cash Sales",
        "Card Sales",
        "Opening",
        "Refunds",
        "Cash Drops",
        "Driver Given",
        "Driver Returned",
        "Transferred Staff",
        "Transferred Staff Returns",
        "Staff Payouts",
        "Expected",
        "Counted Cash",
        "Closing",
        "Expected In Drawer",
        "STAFF PAYOUTS",
        "EXPENSES",
        "Total Expenses",
        "Other",
        "Cashier",
        "Manager",
        "Driver",
        "Kitchen",
        "Server",
        "Z REPORT",
        "Date",
        "Generated",
        "Shift",
        "Shifts",
        "SALES",
        "Gross",
        "Tax",
        "Discounts",
        "Net",
        "Tips",
        "PAYMENTS",
        "Platform Online",
        "Platform COD",
        "Voids",
        "Collected",
        "ORDER BREAKDOWN",
        "Dine-in",
        "Takeaway",
        "Delivery",
        "Repairs",
        "STAFF",
        "TOTAL",
        "Payout",
        "Starting",
        "STAFF PAYMENT",
        "Staff Payment",
        "Note",
        "PLATFORMS",
        "Platforms Total",
        "CASH DRAWER",
        "Till Cash Sales",
        "Net Driver Cash",
        "All Cash Out",
    ];

    #[test]
    fn every_checkout_and_z_label_is_translated_for_every_app_language() {
        for lang in ["el", "de", "fr", "it", "sq"] {
            // Words that are genuinely the same in that language.
            let same: &[&str] = match lang {
                "fr" => &[
                    "Terminal", "Net", "Date", "Manager", "TOTAL", "Role", "Shift", "Shifts",
                    "Note",
                ],
                "de" => &["Terminal", "Manager", "Check-in", "Check-out"],
                "it" => &["Manager"],
                _ => &[],
            };
            for key in CHECKOUT_AND_Z_PRINT_KEYS {
                if same.contains(key) {
                    continue;
                }
                assert_ne!(
                    receipt_label(lang, key),
                    *key,
                    "{lang} prints {key:?} in English"
                );
            }
        }
    }

    #[test]
    fn checkout_and_z_slips_follow_the_app_language_fr_and_el() {
        let english = [
            "SHIFT CHECKOUT",
            "Z REPORT",
            "Orders",
            "Sales",
            "Cash Sales",
            "Card Sales",
            "Opening",
            "Refunds",
            "Expenses",
            "Cash Drops",
            "Driver Given",
            "Driver Returned",
            "Transferred Staff",
            "Transferred Staff Returns",
            "Staff Payouts",
            "STAFF PAYOUTS",
            "Expected",
            "Counted Cash",
            "Variance",
            "Expected In Drawer",
            "Tips Received",
            "EXPENSES",
            "Total Expenses",
            "SALES",
            "PAYMENTS",
            "Gross",
            "Discounts",
            "Tips",
            "ORDER BREAKDOWN",
            "Dine-in",
            "Takeaway",
            "Delivery",
            "STAFF",
            "STAFF PAYMENT",
            "CASH DRAWER",
            "Till Cash Sales",
            "Net Driver Cash",
            "All Cash Out",
            "Collected",
            "Cashier",
            "Driver",
            "Currency",
            "Role",
            "Staff",
            "Check-in",
            "Check-out",
            "Generated",
            "Payout",
            "Starting",
            "Cash",
            "Card",
        ];
        let documents = [
            ReceiptDocument::ShiftCheckout(field_cashier_checkout()),
            ReceiptDocument::ZReport(field_z_report()),
        ];
        for (lang, title_checkout, title_z) in [
            ("fr", "CLÔTURE DE SERVICE", "RAPPORT Z"),
            ("el", "ΚΛΕΙΣΙΜΟ ΒΑΡΔΙΑΣ", "ΑΝΑΦΟΡΑ Z"),
        ] {
            let cfg = slip_cfg(lang, "€");
            for (document, title) in documents.iter().zip([title_checkout, title_z]) {
                let html = render_html(document, &cfg);
                assert!(html.contains(title), "{lang} title {title:?} missing");
                for word in english {
                    if receipt_label(lang, word) == word {
                        continue;
                    }
                    for pattern in [
                        format!(">{word}<"),
                        format!(">{word} ("),
                        format!(">{word}:"),
                    ] {
                        assert!(
                            !html.contains(&pattern),
                            "{lang} slip prints English {word:?}:\n{html}"
                        );
                    }
                }
            }
        }
        // The text slip follows the language too (French survives the
        // Latin code page as ASCII).
        let fr_text = escpos_text(
            &ReceiptDocument::ShiftCheckout(field_cashier_checkout()),
            &slip_cfg("fr", "€"),
        );
        assert!(fr_text.contains("CLOTURE DE SERVICE"));
        assert!(fr_text.contains("Especes comptees"));
        assert!(!fr_text.contains("Counted Cash"));
        assert!(!fr_text.contains("SHIFT CHECKOUT"));
    }

    #[test]
    fn staff_roles_print_in_the_app_language() {
        assert_eq!(receipt_role_text("fr", "waiter"), "Serveur");
        assert_eq!(receipt_role_text("el", "waiter"), "Σερβιτόρος");
        assert_eq!(receipt_role_text("fr", "manager"), "Manager");
        assert_eq!(receipt_role_text("el", ""), "Προσωπικό");
        let payment = ZReportStaffPaymentEntry {
            staff_name: "Ana".into(),
            role: "waiter".into(),
            amount: 10.0,
            ..ZReportStaffPaymentEntry::default()
        };
        assert_eq!(
            z_report_staff_payment_detail_label("it", &payment),
            "Ana (Cameriere)"
        );
    }

    // ---------------------------------------------------------------------
    // Coordinator follow-up of 13/10/2026 (Android parity): signed variance,
    // no "-0.00", completed/canceled labels, platform dates and no invented
    // euro on any print.
    // ---------------------------------------------------------------------

    fn line_with<'a>(text: &'a str, label: &str) -> &'a str {
        text.lines()
            .find(|line| line.contains(label))
            .unwrap_or_else(|| panic!("missing {label:?} in:\n{text}"))
    }

    #[test]
    fn variance_prints_its_sign_and_never_a_negative_zero() {
        assert_eq!(signed_money(2.5, money), "+2.50");
        assert_eq!(signed_money(-2.5, money), "-2.50");
        assert_eq!(signed_money(0.0, money), "0.00");
        assert_eq!(signed_money(-0.0, money), "0.00");
        assert_eq!(signed_money(-0.004, money), "0.00");
        assert_eq!(signed_money(f64::NAN, money), "0.00");
        assert_eq!(money(-0.0), "0.00");
        assert_eq!(money(-0.004), "0.00");
        assert_eq!(money_locale(-0.001, true), "0,00");
        // The raster slip places the currency after the amount, as it does
        // on every other line.
        assert_eq!(
            signed_money(2.5, |amount| money_with_currency_locale(
                amount, " CHF", true
            )),
            "+2,50 CHF"
        );
        assert_eq!(
            signed_money(-2.5, |amount| money_with_currency_locale(
                amount, " CHF", true
            )),
            "-2,50 CHF"
        );
        assert_eq!(
            signed_money(0.0, |amount| money_with_currency_locale(
                amount, " CHF", true
            )),
            "0,00 CHF"
        );
        assert_eq!(gift_close_variance(345, "EUR", false), "+3.45 €");
        assert_eq!(gift_close_variance(-345, "EUR", false), "-3.45 €");
        assert_eq!(gift_close_variance(0, "EUR", false), "0.00 €");
    }

    #[test]
    fn z_and_checkout_variance_lines_are_signed_on_every_renderer() {
        let cfg = slip_cfg("en", "CHF");
        for (variance, expected) in [
            (2.5, "+2.50"),
            (-2.5, "-2.50"),
            (0.0, "0.00"),
            (-0.0, "0.00"),
            (-0.001, "0.00"),
        ] {
            let mut z = lpp_z_report();
            z.cash_variance = variance;
            let z_doc = ReceiptDocument::ZReport(z);
            let html = render_html(&z_doc, &cfg);
            assert!(
                html.contains(&format!(
                    "<strong>Variance</strong><strong>{expected}</strong>"
                )),
                "Z html for {variance}:\n{html}"
            );
            let text = escpos_text(&z_doc, &cfg);
            let line = line_with(&text, "Variance");
            assert!(line.contains(expected), "Z text {variance}: {line:?}");
            assert!(
                !line.contains("-0.00") && !line.contains("+0.00"),
                "{line:?}"
            );

            let mut checkout = lpp_cashier_checkout();
            checkout.variance_amount = Some(variance);
            let checkout_doc = ReceiptDocument::ShiftCheckout(checkout);
            let html = render_html(&checkout_doc, &cfg);
            assert!(
                html.contains(&format!("<span>Variance</span><span>{expected}</span>")),
                "checkout html for {variance}:\n{html}"
            );
            let text = escpos_text(&checkout_doc, &cfg);
            let line = line_with(&text, "Variance");
            assert!(
                line.contains(expected),
                "checkout text {variance}: {line:?}"
            );
            assert!(
                !line.contains("-0.00") && !line.contains("+0.00"),
                "{line:?}"
            );
            for output in [html, text] {
                assert!(!output.contains("-0.00"), "negative zero in:\n{output}");
            }
        }

        // The driver checkout's variance (actual return minus the amount to
        // return) is signed too.
        for (closing, expected) in [(105.0, "+1.00"), (103.0, "-1.00"), (104.0, "0.00")] {
            let doc = ShiftCheckoutDoc {
                role_type: "driver".into(),
                opening_amount: 20.0,
                amount_to_return: 104.0,
                closing_amount: Some(closing),
                ..ShiftCheckoutDoc::default()
            };
            let variance = driver_slip_rows(&doc)
                .into_iter()
                .find(|row| row.label_key == "Variance")
                .expect("driver variance");
            assert_eq!(variance.format(money), expected);
        }
    }

    #[test]
    fn completed_and_canceled_labels_print_in_the_app_language() {
        assert_eq!(
            status_label_text("fr", "\u{2713} COMPLETED"),
            "\u{2713} TERMINÉE"
        );
        assert_eq!(
            status_label_text("el", "\u{2717} CANCELED"),
            "\u{2717} ΑΚΥΡΩΘΗΚΕ"
        );
        assert_eq!(
            status_label_text("en", "\u{2713} COMPLETED"),
            "\u{2713} COMPLETED"
        );
        // Any other banner is already built in the app language.
        assert_eq!(status_label_text("fr", "WOLT · PAYEE"), "WOLT · PAYEE");
        for lang in ["el", "de", "fr", "it", "sq"] {
            for key in ["COMPLETED", "CANCELED", "TEST ORDER"] {
                assert_ne!(receipt_label(lang, key), key, "{lang}: {key}");
            }
        }
        let doc = OrderReceiptDoc {
            order_id: "o-1".into(),
            order_number: "12".into(),
            order_type: "pickup".into(),
            status: "cancelled".into(),
            status_label: Some("\u{2717} CANCELED".into()),
            ..OrderReceiptDoc::default()
        };
        let cfg = slip_cfg("fr", "CHF");
        let html = render_html(&ReceiptDocument::OrderReceipt(doc.clone()), &cfg);
        assert!(html.contains("ANNULÉE"), "{html}");
        assert!(html.contains("status-banner canceled"));
        assert!(!html.contains("CANCELED"));
        let text = escpos_text(&ReceiptDocument::OrderReceipt(doc), &cfg);
        assert!(!text.contains("CANCELED"), "{text}");
    }

    #[test]
    fn platform_slip_date_follows_the_app_language() {
        let created = "2026-08-27T10:00:00Z";
        let athens = Some(chrono_tz::Europe::Athens);
        assert_eq!(
            platform_long_date("el", created, athens).as_deref(),
            Some("27 Αυγούστου 2026")
        );
        assert_eq!(
            platform_long_date("fr", created, athens).as_deref(),
            Some("27 août 2026")
        );
        assert_eq!(
            platform_long_date("de", created, athens).as_deref(),
            Some("27. August 2026")
        );
        assert_eq!(
            platform_long_date("it", created, athens).as_deref(),
            Some("27 agosto 2026")
        );
        assert_eq!(
            platform_long_date("sq", created, athens).as_deref(),
            Some("27 gusht 2026")
        );
        assert_eq!(
            platform_long_date("en", created, athens).as_deref(),
            Some("27 August 2026")
        );
        assert_eq!(platform_long_date("fr", "2026-13-01", athens), None);
        // A bare calendar date prints as given.
        assert_eq!(
            platform_long_date("en", "2026-08-27", athens).as_deref(),
            Some("27 August 2026")
        );
    }

    #[test]
    fn platform_slip_date_is_the_stores_day_not_the_utc_day() {
        // 00:30 on 27/08 in Athens is still 26/08 in UTC.
        let created = "2026-08-26T21:30:00Z";
        assert_eq!(
            platform_long_date("el", created, Some(chrono_tz::Europe::Athens)).as_deref(),
            Some("27 Αυγούστου 2026")
        );
        assert_eq!(
            platform_long_date("en", created, Some(chrono_tz::America::New_York)).as_deref(),
            Some("26 August 2026")
        );
    }

    #[test]
    fn raster_prints_never_invent_a_euro_for_an_unknown_unit() {
        let fonts = cached_raster_fonts();
        let unknown = LayoutConfig {
            currency_symbol: String::new(),
            ..LayoutConfig::default()
        };
        assert_eq!(resolve_raster_currency_symbol(&unknown, fonts), "");
        let swiss = LayoutConfig {
            currency_symbol: " CHF".into(),
            ..LayoutConfig::default()
        };
        assert_eq!(resolve_raster_currency_symbol(&swiss, fonts), " CHF");
    }

    // Review of 13/10/2026: drawer movements never print a double sign.
    #[test]
    fn negative_drawer_movements_never_print_a_double_sign() {
        use CheckoutValue::{In, Out};
        assert_eq!(
            CheckoutRow::new("Cash Drops", Out(5.0)).format(money),
            "-5.00"
        );
        assert_eq!(
            CheckoutRow::new("Cash Drops", Out(-5.0)).format(money),
            "+5.00"
        );
        assert_eq!(
            CheckoutRow::new("Driver Returned", In(5.0)).format(money),
            "+5.00"
        );
        assert_eq!(
            CheckoutRow::new("Driver Returned", In(-5.0)).format(money),
            "-5.00"
        );

        let row = |sign, amount| DrawerEquationRow {
            label_key: "Till Cash Sales",
            amount,
            sign,
        };
        let fmt = |r| format_drawer_equation_amount(r, money);
        assert_eq!(fmt(row(DrawerEquationSign::Add, 12.0)), "+12.00");
        assert_eq!(fmt(row(DrawerEquationSign::Add, -12.0)), "-12.00");
        assert_eq!(fmt(row(DrawerEquationSign::Subtract, 3.0)), "-3.00");
        assert_eq!(fmt(row(DrawerEquationSign::Subtract, -3.0)), "+3.00");
        assert_eq!(fmt(row(DrawerEquationSign::Signed, -4.0)), "-4.00");
        assert_eq!(fmt(row(DrawerEquationSign::Plain, -5.0)), "-5.00");
        assert_eq!(fmt(row(DrawerEquationSign::Plain, 0.0)), "0.00");
        assert_eq!(fmt(row(DrawerEquationSign::Plain, -0.0)), "0.00");

        let mut checkout = lpp_cashier_checkout();
        checkout.cash_drops = -5.0;
        checkout.driver_cash_returned = -2.0;
        let mut z = lpp_z_report();
        z.drawer_cash_sales = Some(-12.0);
        z.refunds_total = -3.0;
        let cfg = slip_cfg("en", "CHF");
        for document in [
            ReceiptDocument::ShiftCheckout(checkout),
            ReceiptDocument::ZReport(z),
        ] {
            for output in html_and_text(&document, &cfg) {
                for bad in ["--", "+-", "-+"] {
                    let amounts = output
                        .match_indices(bad)
                        .filter(|(index, _)| {
                            output[index + bad.len()..]
                                .chars()
                                .next()
                                .is_some_and(|ch| ch.is_ascii_digit())
                        })
                        .count();
                    assert_eq!(amounts, 0, "double sign {bad:?} in:\n{output}");
                }
            }
        }
    }

    /// Offline week (founder 21/10/2026): a Z closed on this till without a
    /// connection prints a pending-upload header under its title, and the
    /// records a manager set aside print in a "Not on the server" section,
    /// in the store's language; any other Z prints neither.
    #[test]
    fn a_local_z_prints_its_pending_upload_header_and_the_set_aside_records() {
        let local = ReceiptDocument::ZReport(ZReportDoc {
            report_date: "2026-10-21".to_string(),
            generated_at: "2026-10-21T22:00:00Z".to_string(),
            pending_upload: true,
            not_on_server: vec![
                ZReportNotOnServerEntry {
                    table: "payments".to_string(),
                    amount: Some(12.5),
                },
                ZReportNotOnServerEntry {
                    table: "staff_shifts".to_string(),
                    amount: None,
                },
            ],
            ..ZReportDoc::default()
        });
        let online = ReceiptDocument::ZReport(ZReportDoc {
            report_date: "2026-10-21".to_string(),
            generated_at: "2026-10-21T22:00:00Z".to_string(),
            ..ZReportDoc::default()
        });

        let greek = LayoutConfig {
            language: "el".to_string(),
            ..LayoutConfig::default()
        };
        let html = render_html(&local, &greek);
        assert!(html.contains("Αναμένει αποστολή: έκλεισε σε αυτό το ταμείο χωρίς σύνδεση"));
        assert!(html.contains("ΔΕΝ ΕΦΤΑΣΑΝ ΣΤΟΝ ΔΙΑΚΟΜΙΣΤΗ"));
        assert!(html.contains("Πληρωμή"));
        assert!(html.contains("Βάρδια"));
        let header = html.find("Αναμένει αποστολή").unwrap();
        let title = html.find(receipt_label("el", "Z REPORT")).unwrap();
        assert!(title < header, "the header sits under the title");
        let plain = render_html(&online, &greek);
        assert!(!plain.contains("Αναμένει αποστολή"));
        assert!(!plain.contains("ΔΕΝ ΕΦΤΑΣΑΝ ΣΤΟΝ ΔΙΑΚΟΜΙΣΤΗ"));

        for lang in ["el", "de", "fr", "it", "sq"] {
            for key in [
                Z_PENDING_UPLOAD_LABEL,
                Z_NOT_ON_SERVER_LABEL,
                "Payment",
                "Driver earning",
                "Cash return",
                "Record",
            ] {
                assert_ne!(receipt_label(lang, key), key, "{lang}: {key}");
            }
        }

        let english = LayoutConfig::default();
        let text = escpos_text(&local, &english);
        assert!(text.contains("Pending upload"));
        assert!(text.contains(Z_NOT_ON_SERVER_LABEL));
        assert!(text.contains("12.50") || text.contains("12,50"));
        let plain_text = escpos_text(&online, &english);
        assert!(!plain_text.contains("Pending upload"));
        assert!(!plain_text.contains(Z_NOT_ON_SERVER_LABEL));
    }

    #[test]
    fn repairs_p5_print_filter_matches_only_secret_tokens() {
        for value in [
            "Main Street",
            "Triumph Street Triple",
            "Priceman",
            "Total Repair",
            "pinwheel",
            "passwordless",
            "\u{03b1}pin\u{03b2}",
            "Payment receipt",
            "VAT",
        ] {
            assert_eq!(sanitize_repair_print_text(value, 160).unwrap(), value);
        }
        for value in [
            "PIN 1234",
            "password",
            "cvv",
            "pan",
            "(PaN)",
            "safe/PASSWORD",
        ] {
            assert!(sanitize_repair_print_text(value, 160).is_err(), "{value}");
        }
    }
}
