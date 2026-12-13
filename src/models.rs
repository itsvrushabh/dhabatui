use serde::{Deserialize, Serialize};

/// Master item defined in the menu catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuItem {
    pub code: String,
    pub name: String,
    pub category: String,
    /// Price stored in integer paise (1 Rupee = 100 Paise).
    pub price_paise: u32,
}

impl MenuItem {
    pub fn new(
        code: impl Into<String>,
        name: impl Into<String>,
        category: impl Into<String>,
        price_paise: u32,
    ) -> Self {
        Self {
            code: code.into(),
            name: name.into(),
            category: category.into(),
            price_paise,
        }
    }
}

/// An item line in an order / active cart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CartItem {
    pub code: String,
    pub name: String,
    /// Unit price in paise. Can be altered on the go for this order.
    pub price_paise: u32,
    pub quantity: u32,
    /// Indicates whether this item was added as an ad-hoc custom/making charge.
    pub is_custom: bool,
}

impl CartItem {
    pub fn from_menu(item: &MenuItem, quantity: u32) -> Self {
        Self {
            code: item.code.clone(),
            name: item.name.clone(),
            price_paise: item.price_paise,
            quantity,
            is_custom: false,
        }
    }

    pub fn new_custom(
        code: impl Into<String>,
        name: impl Into<String>,
        price_paise: u32,
        quantity: u32,
    ) -> Self {
        Self {
            code: code.into(),
            name: name.into(),
            price_paise,
            quantity,
            is_custom: true,
        }
    }

    /// Computes the total for this line item in paise.
    pub fn line_total_paise(&self) -> u32 {
        self.price_paise.saturating_mul(self.quantity)
    }
}

/// Status of a dining table or order counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableStatus {
    Vacant,
    Ordering,
    Served,
    Billed,
}

impl TableStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TableStatus::Vacant => "Vacant",
            TableStatus::Ordering => "Ordering",
            TableStatus::Served => "Served",
            TableStatus::Billed => "Billed",
        }
    }

    pub fn color_code(&self) -> &'static str {
        match self {
            TableStatus::Vacant => "#718096",   // Slate gray
            TableStatus::Ordering => "#f59e0b", // Amber
            TableStatus::Served => "#06b6d4",   // Cyan
            TableStatus::Billed => "#10b981",   // Green
        }
    }
}

/// Payment method used for settling a bill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PaymentMethod {
    #[default]
    Cash,
    Upi,
    Credit,
}

impl PaymentMethod {
    pub fn as_str(&self) -> &'static str {
        match self {
            PaymentMethod::Cash => "Cash",
            PaymentMethod::Upi => "UPI / Online",
            PaymentMethod::Credit => "Khaata (Credit)",
        }
    }

    pub fn short_code(&self) -> &'static str {
        match self {
            PaymentMethod::Cash => "CASH",
            PaymentMethod::Upi => "UPI",
            PaymentMethod::Credit => "KHAATA",
        }
    }
}

/// Active dining table with its cart and operational status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableOrder {
    pub id: String,
    pub label: String,
    pub status: TableStatus,
    pub items: Vec<CartItem>,
    pub opened_at: Option<String>,
}

impl TableOrder {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            status: TableStatus::Vacant,
            items: Vec::new(),
            opened_at: None,
        }
    }

    pub fn summary(&self) -> BillSummary {
        BillSummary::calculate(&self.items)
    }

    pub fn summary_with_tax(
        &self,
        enable_gst: bool,
        cgst_permille: u32,
        sgst_permille: u32,
    ) -> BillSummary {
        BillSummary::calculate_with_tax(&self.items, enable_gst, cgst_permille, sgst_permille)
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Aggregated financial summary for an order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BillSummary {
    pub subtotal_paise: u32,
    /// Central GST (2.5%).
    pub cgst_paise: u32,
    /// State GST (2.5%).
    pub sgst_paise: u32,
    /// Grand total payable in paise.
    pub total_paise: u32,
    /// Total count of physical items (sum of quantities).
    pub total_items: u32,
    /// Total number of distinct cart lines.
    pub total_lines: usize,
}

impl BillSummary {
    /// Computes financial breakdown from a slice of cart items with default 5% GST.
    pub fn calculate(items: &[CartItem]) -> Self {
        Self::calculate_with_tax(items, true, 25, 25)
    }

    /// Computes financial breakdown with configurable tax rates.
    pub fn calculate_with_tax(
        items: &[CartItem],
        enable_gst: bool,
        cgst_permille: u32,
        sgst_permille: u32,
    ) -> Self {
        let mut subtotal: u64 = 0;
        let mut total_items: u64 = 0;

        for item in items {
            subtotal = subtotal.saturating_add(item.line_total_paise() as u64);
            total_items = total_items.saturating_add(item.quantity as u64);
        }

        let cgst = if enable_gst && subtotal > 0 && cgst_permille > 0 {
            (subtotal.saturating_mul(cgst_permille as u64) + 500) / 1000
        } else {
            0
        };

        let sgst = if enable_gst && subtotal > 0 && sgst_permille > 0 {
            (subtotal.saturating_mul(sgst_permille as u64) + 500) / 1000
        } else {
            0
        };

        let total = subtotal.saturating_add(cgst).saturating_add(sgst);

        Self {
            subtotal_paise: subtotal as u32,
            cgst_paise: cgst as u32,
            sgst_paise: sgst as u32,
            total_paise: total as u32,
            total_items: total_items as u32,
            total_lines: items.len(),
        }
    }
}

/// Final historical invoice record stored in redb.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillRecord {
    pub id: u64,
    pub table_id: String,
    pub timestamp: String,
    pub items: Vec<CartItem>,
    pub summary: BillSummary,
    #[serde(default)]
    pub payment_method: PaymentMethod,
}

/// Aggregated day-end / shift closure sales summary (Z-Report).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyReport {
    pub date: String,
    pub total_bills: u32,
    pub total_items_sold: u32,
    pub subtotal_paise: u64,
    pub cgst_paise: u64,
    pub sgst_paise: u64,
    pub grand_total_paise: u64,
    pub dine_in_bills: u32,
    pub dine_in_total_paise: u64,
    pub parcel_bills: u32,
    pub parcel_total_paise: u64,
    pub top_items: Vec<(String, u32, u64)>,
}

/// Formats integer paise into a standard Rupee string (`₹XX.YY`).
pub fn format_paise(paise: u32) -> String {
    let rupees = paise / 100;
    let fraction = paise % 100;
    format!("₹{}.{:02}", rupees, fraction)
}

/// Formats integer paise stored as u64 into a standard Rupee string (`₹XX.YY`).
pub fn format_paise_u64(paise: u64) -> String {
    let rupees = paise / 100;
    let fraction = paise % 100;
    format!("₹{}.{:02}", rupees, fraction)
}

/// Returns a prefix of `s` containing at most `max_chars` Unicode scalar values.
/// Never slices inside a multi-byte UTF-8 character.
pub fn truncate_chars(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Parses an input string representing Rupees (e.g. "140", "140.50", "₹180.00")
/// into integer paise.
pub fn parse_rupees_to_paise(input: &str) -> Result<u32, String> {
    let mut cleaned = input.trim();
    loop {
        let next = cleaned
            .trim_start_matches('₹')
            .trim_start_matches("Rs.")
            .trim_start_matches("rs.")
            .trim_start_matches("RS.")
            .trim_start_matches("Rs")
            .trim_start_matches("rs")
            .trim_start_matches("RS")
            .trim();
        if next.len() == cleaned.len() {
            break;
        }
        cleaned = next;
    }

    if cleaned.is_empty() {
        return Err("Price cannot be empty".to_string());
    }

    if let Some((rupee_str, paise_str)) = cleaned.split_once('.') {
        if rupee_str.is_empty() && paise_str.is_empty() {
            return Err("Price cannot be empty".to_string());
        }
        if !rupee_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid rupee amount: '{rupee_str}'"));
        }
        if !paise_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid paise decimal: '{paise_str}'"));
        }

        let rupees: u32 = if rupee_str.is_empty() {
            0
        } else {
            rupee_str
                .parse()
                .map_err(|_| format!("Invalid rupee amount: '{rupee_str}'"))?
        };

        let paise_fraction: u32 = match paise_str.len() {
            0 => 0,
            1 => {
                let digit: u32 = paise_str
                    .parse()
                    .map_err(|_| format!("Invalid paise decimal: '{paise_str}'"))?;
                digit * 10
            }
            2 => paise_str
                .parse()
                .map_err(|_| format!("Invalid paise decimal: '{paise_str}'"))?,
            _ => {
                return Err(format!(
                    "Paise supports at most 2 decimal digits: '{paise_str}'"
                ));
            }
        };

        rupees
            .checked_mul(100)
            .and_then(|r| r.checked_add(paise_fraction))
            .ok_or_else(|| "Price value overflowed".to_string())
    } else {
        if !cleaned.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Invalid rupee number: '{cleaned}'"));
        }
        let rupees: u32 = cleaned
            .parse()
            .map_err(|_| format!("Invalid rupee number: '{cleaned}'"))?;
        rupees
            .checked_mul(100)
            .ok_or_else(|| "Price value overflowed".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_paise() {
        assert_eq!(format_paise(0), "₹0.00");
        assert_eq!(format_paise(50), "₹0.50");
        assert_eq!(format_paise(13000), "₹130.00");
        assert_eq!(format_paise(18055), "₹180.55");
    }

    #[test]
    fn test_parse_rupees_to_paise() {
        assert_eq!(parse_rupees_to_paise("130").unwrap(), 13000);
        assert_eq!(parse_rupees_to_paise("130.00").unwrap(), 13000);
        assert_eq!(parse_rupees_to_paise("130.5").unwrap(), 13050);
        assert_eq!(parse_rupees_to_paise("₹210.75").unwrap(), 21075);
        assert_eq!(parse_rupees_to_paise("Rs 50").unwrap(), 5000);
        assert_eq!(parse_rupees_to_paise("Rs. 75.5").unwrap(), 7550);
        assert_eq!(parse_rupees_to_paise(".50").unwrap(), 50);
        assert!(parse_rupees_to_paise("-10").is_err());
        assert!(parse_rupees_to_paise("+10").is_err());
        assert!(parse_rupees_to_paise("10.+5").is_err());
        assert!(parse_rupees_to_paise("10.₹").is_err());
        assert!(parse_rupees_to_paise("10.50abc").is_err());
        assert!(parse_rupees_to_paise("10.999").is_err());
        assert!(parse_rupees_to_paise(".").is_err());
        assert!(parse_rupees_to_paise("abc").is_err());
    }

    #[test]
    fn test_truncate_chars_utf8_safe() {
        let hindi = "स्पेशल मटन हांडी तड़का मसाला";
        let truncated = truncate_chars(hindi, 10);
        assert_eq!(truncated.chars().count(), 10);
        assert!(hindi.starts_with(truncated));

        let mixed = "1/2kg ₹Special🍲Dish With Long Name";
        for limit in [0, 1, 7, 15, 22, 26, 30, 100] {
            let s = truncate_chars(mixed, limit);
            assert!(s.chars().count() <= limit);
        }
    }

    #[test]
    fn test_bill_calculation_and_gst() {
        let items = vec![
            CartItem {
                code: "101".to_string(),
                name: "Dal Tadka".to_string(),
                price_paise: 13000,
                quantity: 2,
                is_custom: false,
            },
            CartItem {
                code: "202".to_string(),
                name: "Butter Naan".to_string(),
                price_paise: 4500,
                quantity: 4,
                is_custom: false,
            },
        ];

        let summary = BillSummary::calculate(&items);
        assert_eq!(summary.subtotal_paise, 44000);
        assert_eq!(summary.cgst_paise, 1100);
        assert_eq!(summary.sgst_paise, 1100);
        assert_eq!(summary.total_paise, 46200);
        assert_eq!(summary.total_items, 6);
        assert_eq!(summary.total_lines, 2);
    }

    #[test]
    fn test_table_order_lifecycle() {
        let mut table = TableOrder::new("T1", "Table 1");
        assert_eq!(table.status, TableStatus::Vacant);
        assert!(table.is_empty());

        table.items.push(CartItem {
            code: "101".to_string(),
            name: "Dal Tadka".to_string(),
            price_paise: 13000,
            quantity: 1,
            is_custom: false,
        });
        table.status = TableStatus::Ordering;

        assert_eq!(table.summary().total_paise, 13650);
        assert_eq!(table.status.as_str(), "Ordering");
    }
}
