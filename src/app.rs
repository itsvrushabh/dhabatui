use crate::config::AppConfig;
use crate::db::{Database, DbError};
use crate::models::{
    format_paise, parse_rupees_to_paise, BillRecord, CartItem, DailyReport, MenuItem,
    PaymentMethod, TableOrder, TableStatus,
};
use crate::web::{DashboardData, WebServerHandle};
use chrono::Local;
use ratatui::widgets::{ListState, TableState};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePane {
    Menu,
    Cart,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputMode {
    Normal,
    QuickCode,
    SearchingMenu,
    SelectingPaymentMethod,
    ViewingDailyReport,
    ViewingHistory,
    EditingPrice,
    AddingCustomName,
    AddingCustomPrice,
    ConfirmQuit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastType {
    Success,
    Info,
    Error,
}

pub struct App {
    pub db: Database,
    pub menu: Vec<MenuItem>,
    pub menu_state: ListState,
    pub tables: Vec<TableOrder>,
    pub active_table_idx: usize,
    pub cart_state: TableState,
    pub active_pane: ActivePane,
    pub input_mode: InputMode,
    pub search_query: String,
    pub selected_category: Option<String>,
    pub quick_code_buffer: String,
    pub input_buffer: String,
    pub pending_custom_name: String,
    pub toast: Option<(String, Instant, ToastType)>,
    pub should_quit: bool,
    pub web_handle: Option<WebServerHandle>,
    pub recent_bills: Vec<BillRecord>,
    pub daily_report: Option<DailyReport>,
    pub history_bills: Vec<BillRecord>,
    pub history_selected_idx: usize,
    pub config: AppConfig,
    #[cfg(test)]
    pub(crate) simulate_active_save_error: bool,
}

impl App {
    pub fn new(db: Database) -> Result<Self, DbError> {
        Self::with_config(db, AppConfig::load())
    }

    pub fn with_config(db: Database, config: AppConfig) -> Result<Self, DbError> {
        let menu = db.get_menu()?;
        let mut menu_state = ListState::default();
        if !menu.is_empty() {
            menu_state.select(Some(0));
        }

        let mut cart_state = TableState::default();
        cart_state.select(None);

        let mut tables = Vec::new();
        if !config.tables.custom_labels.is_empty() {
            for (idx, label) in config.tables.custom_labels.iter().enumerate() {
                tables.push(TableOrder::new(format!("T{}", idx + 1), label));
            }
        } else {
            let count = config.tables.count.max(1);
            for i in 1..=count {
                tables.push(TableOrder::new(format!("T{i}"), format!("Table {i}")));
            }
        }
        tables.push(TableOrder::new("Parcel", "Parcel / Takeaway"));

        let mut restore_error: Option<String> = None;
        match db.load_active_tables() {
            Ok(saved_tables) => {
                for saved in saved_tables {
                    if let Some(existing) = tables.iter_mut().find(|t| t.id == saved.id) {
                        existing.status = saved.status;
                        existing.items = saved.items;
                        existing.opened_at = saved.opened_at;
                    } else if !saved.items.is_empty() {
                        let insert_idx = tables.len().saturating_sub(1);
                        tables.insert(insert_idx, saved);
                    }
                }
            }
            Err(err) => {
                tracing::error!(%err, "Failed to load persisted active table orders");
                restore_error = Some(format!("Warning: failed to restore saved orders: {err}"));
            }
        }

        if let Some(first) = tables.first() {
            if !first.items.is_empty() {
                cart_state.select(Some(0));
            }
        }

        let recent_bills = db.get_recent_bills(10).unwrap_or_default();

        let mut app = Self {
            db,
            menu,
            menu_state,
            tables,
            active_table_idx: 0,
            cart_state,
            active_pane: ActivePane::Menu,
            input_mode: InputMode::Normal,
            search_query: String::new(),
            selected_category: None,
            quick_code_buffer: String::new(),
            input_buffer: String::new(),
            pending_custom_name: String::new(),
            toast: Some((
                "Welcome to DhabaTUI! Press 't' to switch tables, 'p' to settle.".to_string(),
                Instant::now(),
                ToastType::Info,
            )),
            should_quit: false,
            web_handle: None,
            recent_bills,
            daily_report: None,
            history_bills: Vec::new(),
            history_selected_idx: 0,
            config: config.clone(),
            #[cfg(test)]
            simulate_active_save_error: false,
        };

        // Start LAN web server if enabled
        if config.web.enabled {
            let initial_data = DashboardData::build(&app.tables, &app.recent_bills, "Detecting...");
            match crate::web::start_lan_server(initial_data) {
                Ok(handle) => {
                    let url = handle.lan_url.clone();
                    app.web_handle = Some(handle);
                    app.sync_web_dashboard();
                    app.set_toast(format!("Live LAN Web Dashboard: {url}"), ToastType::Info);
                }
                Err(err) => {
                    tracing::error!(%err, "Could not start LAN web server");
                }
            }
        }

        if let Some(err_msg) = restore_error {
            app.set_toast(err_msg, ToastType::Error);
        }

        Ok(app)
    }

    #[allow(dead_code)]
    pub fn lan_url(&self) -> Option<&str> {
        self.web_handle.as_ref().map(|h| h.lan_url.as_str())
    }

    pub fn sync_web_dashboard(&self) {
        if let Some(handle) = &self.web_handle {
            let data = DashboardData::build(&self.tables, &self.recent_bills, &handle.lan_url);
            if let Ok(mut lock) = handle.shared_data.write() {
                *lock = data;
            }
        }
    }

    fn save_table_to_db(&self, table: &TableOrder) -> Result<(), DbError> {
        #[cfg(test)]
        if self.simulate_active_save_error {
            return Err(DbError::Io(std::io::Error::other(
                "simulated persistence failure",
            )));
        }
        self.db.save_active_table(table)
    }

    fn persist_active_table(&mut self) {
        if let Some(table) = self.tables.get(self.active_table_idx) {
            if let Err(err) = self.save_table_to_db(table) {
                let label = table.label.clone();
                tracing::error!(table_id = %table.id, %err, "Failed to persist active table order");
                self.set_toast(
                    format!("Warning: failed to save {label} order: {err}"),
                    ToastType::Error,
                );
            }
        }
    }

    pub fn has_active_orders(&self) -> bool {
        self.tables.iter().any(|t| !t.items.is_empty())
    }

    pub fn request_quit(&mut self) {
        if self.has_active_orders() {
            self.input_mode = InputMode::ConfirmQuit;
        } else {
            self.should_quit = true;
        }
    }

    pub fn confirm_quit(&mut self) {
        for table in &self.tables {
            if !table.items.is_empty() {
                if let Err(err) = self.save_table_to_db(table) {
                    let label = table.label.clone();
                    tracing::error!(table_id = %table.id, %err, "Failed to persist active table before exit");
                    self.set_toast(
                        format!("Failed to save {label} before exit: {err}"),
                        ToastType::Error,
                    );
                    return;
                }
            }
        }
        self.should_quit = true;
    }

    pub fn cancel_quit(&mut self) {
        self.input_mode = InputMode::Normal;
    }

    pub fn active_table(&self) -> &TableOrder {
        &self.tables[self.active_table_idx]
    }

    pub fn active_table_mut(&mut self) -> &mut TableOrder {
        &mut self.tables[self.active_table_idx]
    }

    /// Periodic tick to clear expired toasts.
    pub fn tick(&mut self) {
        if let Some((_, timestamp, _)) = &self.toast {
            if timestamp.elapsed() > Duration::from_secs(4) {
                self.toast = None;
            }
        }
    }

    pub fn set_toast(&mut self, message: impl Into<String>, toast_type: ToastType) {
        self.toast = Some((message.into(), Instant::now(), toast_type));
    }

    // --- Table Navigation ---

    pub fn next_table(&mut self) {
        if self.tables.is_empty() {
            return;
        }
        self.active_table_idx = (self.active_table_idx + 1) % self.tables.len();
        self.on_active_table_changed();
    }

    pub fn previous_table(&mut self) {
        if self.tables.is_empty() {
            return;
        }
        if self.active_table_idx == 0 {
            self.active_table_idx = self.tables.len() - 1;
        } else {
            self.active_table_idx -= 1;
        }
        self.on_active_table_changed();
    }

    pub fn set_table_by_idx(&mut self, idx: usize) {
        if idx < self.tables.len() {
            self.active_table_idx = idx;
            self.on_active_table_changed();
        }
    }

    fn on_active_table_changed(&mut self) {
        let items_len = self.active_table().items.len();
        if items_len > 0 {
            self.cart_state.select(Some(0));
        } else {
            self.cart_state.select(None);
            self.active_pane = ActivePane::Menu;
        }
        let label = self.active_table().label.clone();
        let status = self.active_table().status.as_str();
        self.set_toast(format!("Switched to {label} [{status}]"), ToastType::Info);
    }

    pub fn toggle_active_table_status(&mut self) {
        let table = self.active_table_mut();
        table.status = match table.status {
            TableStatus::Vacant => TableStatus::Ordering,
            TableStatus::Ordering => TableStatus::Served,
            TableStatus::Served => TableStatus::Billed,
            TableStatus::Billed => TableStatus::Ordering,
        };
        let new_status = table.status.as_str();
        let label = table.label.clone();
        self.set_toast(
            format!("{label} status set to {new_status}"),
            ToastType::Success,
        );
        self.persist_active_table();
        self.sync_web_dashboard();
    }

    // --- Menu Filtering & Search ---

    pub fn filtered_menu(&self) -> Vec<MenuItem> {
        self.menu
            .iter()
            .filter(|item| {
                if let Some(ref cat) = self.selected_category {
                    if !item.category.eq_ignore_ascii_case(cat) {
                        return false;
                    }
                }
                if !self.search_query.is_empty() {
                    let query = self.search_query.to_lowercase();
                    let name_match = item.name.to_lowercase().contains(&query);
                    let code_match = item.code.to_lowercase().contains(&query);
                    let cat_match = item.category.to_lowercase().contains(&query);
                    if !name_match && !code_match && !cat_match {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect()
    }

    pub fn available_categories(&self) -> Vec<String> {
        let mut cats = Vec::new();
        for item in &self.menu {
            if !cats.contains(&item.category) {
                cats.push(item.category.clone());
            }
        }
        cats
    }

    pub fn cycle_category(&mut self) {
        let cats = self.available_categories();
        if cats.is_empty() {
            return;
        }
        self.selected_category = match &self.selected_category {
            None => Some(cats[0].clone()),
            Some(current) => {
                if let Some(pos) = cats.iter().position(|c| c == current) {
                    if pos + 1 < cats.len() {
                        Some(cats[pos + 1].clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };
        self.reset_menu_selection();
        let cat_label = self.selected_category.as_deref().unwrap_or("All");
        self.set_toast(format!("Menu category: {cat_label}"), ToastType::Info);
    }

    pub fn reset_menu_selection(&mut self) {
        let len = self.filtered_menu().len();
        if len > 0 {
            self.menu_state.select(Some(0));
        } else {
            self.menu_state.select(None);
        }
    }

    pub fn clear_search_and_filter(&mut self) {
        self.search_query.clear();
        self.selected_category = None;
        self.reset_menu_selection();
    }

    // --- Pane & Item Navigation ---

    pub fn next_item(&mut self) {
        match self.active_pane {
            ActivePane::Menu => {
                let menu_len = self.filtered_menu().len();
                if menu_len == 0 {
                    return;
                }
                let i = match self.menu_state.selected() {
                    Some(i) => {
                        if i >= menu_len - 1 {
                            0
                        } else {
                            i + 1
                        }
                    }
                    None => 0,
                };
                self.menu_state.select(Some(i));
            }
            ActivePane::Cart => {
                let items_len = self.active_table().items.len();
                if items_len == 0 {
                    return;
                }
                let i = match self.cart_state.selected() {
                    Some(i) => {
                        if i >= items_len - 1 {
                            0
                        } else {
                            i + 1
                        }
                    }
                    None => 0,
                };
                self.cart_state.select(Some(i));
            }
        }
    }

    pub fn previous_item(&mut self) {
        match self.active_pane {
            ActivePane::Menu => {
                let menu_len = self.filtered_menu().len();
                if menu_len == 0 {
                    return;
                }
                let i = match self.menu_state.selected() {
                    Some(i) => {
                        if i == 0 {
                            menu_len - 1
                        } else {
                            i - 1
                        }
                    }
                    None => 0,
                };
                self.menu_state.select(Some(i));
            }
            ActivePane::Cart => {
                let items_len = self.active_table().items.len();
                if items_len == 0 {
                    return;
                }
                let i = match self.cart_state.selected() {
                    Some(i) => {
                        if i == 0 {
                            items_len - 1
                        } else {
                            i - 1
                        }
                    }
                    None => 0,
                };
                self.cart_state.select(Some(i));
            }
        }
    }

    pub fn toggle_pane(&mut self) {
        self.active_pane = match self.active_pane {
            ActivePane::Menu => {
                if !self.active_table().items.is_empty() && self.cart_state.selected().is_none() {
                    self.cart_state.select(Some(0));
                }
                ActivePane::Cart
            }
            ActivePane::Cart => ActivePane::Menu,
        };
    }

    // --- Cart Actions on Active Table ---

    pub fn add_selected_menu_item(&mut self) {
        let filtered = self.filtered_menu();
        if let Some(i) = self.menu_state.selected() {
            if let Some(menu_item) = filtered.get(i).cloned() {
                self.add_or_increment_menu_item(&menu_item);
            }
        }
    }

    pub fn add_item_by_code(&mut self, code: &str) -> bool {
        let trimmed = code.trim();
        if let Some(item) = self
            .menu
            .iter()
            .find(|m| m.code.eq_ignore_ascii_case(trimmed))
            .cloned()
        {
            self.add_or_increment_menu_item(&item);
            true
        } else {
            self.set_toast(
                format!("Item with code '{trimmed}' not found"),
                ToastType::Error,
            );
            false
        }
    }

    fn add_or_increment_menu_item(&mut self, item: &MenuItem) {
        let table = &mut self.tables[self.active_table_idx];
        if table.status == TableStatus::Vacant {
            table.status = TableStatus::Ordering;
            table.opened_at = Some(Local::now().format("%H:%M").to_string());
        }

        let table_label = table.label.clone();
        if let Some(pos) = table
            .items
            .iter()
            .position(|c| !c.is_custom && c.code == item.code && c.price_paise == item.price_paise)
        {
            table.items[pos].quantity = table.items[pos].quantity.saturating_add(1);
            let name = table.items[pos].name.clone();
            let qty = table.items[pos].quantity;
            self.cart_state.select(Some(pos));
            self.set_toast(
                format!("{table_label}: Incremented '{name}' (Qty: {qty})"),
                ToastType::Success,
            );
        } else {
            let cart_item = CartItem::from_menu(item, 1);
            table.items.push(cart_item);
            let new_pos = table.items.len() - 1;
            self.cart_state.select(Some(new_pos));
            self.set_toast(
                format!(
                    "{table_label}: Added '{}' ({})",
                    item.name,
                    format_paise(item.price_paise)
                ),
                ToastType::Success,
            );
        }

        self.persist_active_table();
        self.sync_web_dashboard();
    }

    pub fn increment_selected_cart_item(&mut self) {
        let selected = self.cart_state.selected();
        if let Some(i) = selected {
            let table = &mut self.tables[self.active_table_idx];
            if i < table.items.len() {
                table.items[i].quantity = table.items[i].quantity.saturating_add(1);
                let name = table.items[i].name.clone();
                let qty = table.items[i].quantity;
                self.set_toast(
                    format!("Qty increased for '{name}' to {qty}"),
                    ToastType::Success,
                );
                self.persist_active_table();
                self.sync_web_dashboard();
            }
        }
    }

    pub fn decrement_selected_cart_item(&mut self) {
        let selected = self.cart_state.selected();
        if let Some(i) = selected {
            let table = &mut self.tables[self.active_table_idx];
            if i < table.items.len() {
                if table.items[i].quantity > 1 {
                    table.items[i].quantity -= 1;
                    let name = table.items[i].name.clone();
                    let qty = table.items[i].quantity;
                    self.set_toast(
                        format!("Qty decreased for '{name}' to {qty}"),
                        ToastType::Info,
                    );
                } else {
                    let removed = table.items.remove(i);
                    let is_empty = table.items.is_empty();
                    let remaining_len = table.items.len();
                    if is_empty {
                        table.status = TableStatus::Vacant;
                        table.opened_at = None;
                        self.cart_state.select(None);
                        self.active_pane = ActivePane::Menu;
                    } else if i >= remaining_len {
                        self.cart_state.select(Some(remaining_len - 1));
                    }
                    self.set_toast(
                        format!("Removed '{}' from order", removed.name),
                        ToastType::Info,
                    );
                }
                self.persist_active_table();
                self.sync_web_dashboard();
            }
        }
    }

    pub fn delete_selected_cart_item(&mut self) {
        let selected = self.cart_state.selected();
        if let Some(i) = selected {
            let table = &mut self.tables[self.active_table_idx];
            if i < table.items.len() {
                let removed = table.items.remove(i);
                let is_empty = table.items.is_empty();
                let remaining_len = table.items.len();
                if is_empty {
                    table.status = TableStatus::Vacant;
                    table.opened_at = None;
                    self.cart_state.select(None);
                    self.active_pane = ActivePane::Menu;
                } else if i >= remaining_len {
                    self.cart_state.select(Some(remaining_len - 1));
                }
                self.set_toast(format!("Deleted '{}'", removed.name), ToastType::Info);
                self.persist_active_table();
                self.sync_web_dashboard();
            }
        }
    }

    pub fn clear_cart(&mut self) {
        let table = &mut self.tables[self.active_table_idx];
        if table.items.is_empty() {
            self.set_toast("Table order is already empty", ToastType::Info);
        } else {
            table.items.clear();
            table.status = TableStatus::Vacant;
            table.opened_at = None;
            self.cart_state.select(None);
            self.active_pane = ActivePane::Menu;
            self.set_toast("Table order cleared", ToastType::Info);
            self.persist_active_table();
            self.sync_web_dashboard();
        }
    }

    // --- On-the-Go Price Alteration & Custom Making Charges ---

    pub fn start_editing_selected_price(&mut self) {
        let table = self.active_table();
        if let Some(i) = self.cart_state.selected() {
            if let Some(item) = table.items.get(i) {
                let rupees = item.price_paise / 100;
                let remainder = item.price_paise % 100;
                self.input_buffer = format!("{}.{:02}", rupees, remainder);
                self.input_mode = InputMode::EditingPrice;
            }
        } else {
            self.set_toast("Select an item in order to edit price", ToastType::Error);
        }
    }

    pub fn commit_edited_price(&mut self) {
        match parse_rupees_to_paise(&self.input_buffer) {
            Ok(new_paise) => {
                let selected = self.cart_state.selected();
                if let Some(i) = selected {
                    let table = &mut self.tables[self.active_table_idx];
                    if let Some(item) = table.items.get_mut(i) {
                        item.price_paise = new_paise;
                        let name = item.name.clone();
                        self.set_toast(
                            format!("Updated price of '{name}' to {}", format_paise(new_paise)),
                            ToastType::Success,
                        );
                    }
                }
                self.input_buffer.clear();
                self.input_mode = InputMode::Normal;
                self.persist_active_table();
                self.sync_web_dashboard();
            }
            Err(err) => {
                self.set_toast(format!("Invalid price: {err}"), ToastType::Error);
            }
        }
    }

    pub fn start_custom_item(&mut self) {
        self.input_buffer.clear();
        self.pending_custom_name.clear();
        self.input_mode = InputMode::AddingCustomName;
    }

    pub fn commit_custom_name(&mut self) {
        let trimmed = self.input_buffer.trim().to_string();
        if trimmed.is_empty() {
            self.set_toast("Item description cannot be empty", ToastType::Error);
            return;
        }
        self.pending_custom_name = trimmed;
        self.input_buffer.clear();
        self.input_mode = InputMode::AddingCustomPrice;
    }

    pub fn commit_custom_price(&mut self) {
        match parse_rupees_to_paise(&self.input_buffer) {
            Ok(price_paise) => {
                let name = std::mem::take(&mut self.pending_custom_name);
                let custom_item = CartItem::new_custom("CUSTOM", name.clone(), price_paise, 1);
                let table = &mut self.tables[self.active_table_idx];
                if table.status == TableStatus::Vacant {
                    table.status = TableStatus::Ordering;
                    table.opened_at = Some(Local::now().format("%H:%M").to_string());
                }

                table.items.push(custom_item);
                let pos = table.items.len() - 1;
                self.cart_state.select(Some(pos));
                self.active_pane = ActivePane::Cart;
                self.set_toast(
                    format!("Added custom item '{name}' ({})", format_paise(price_paise)),
                    ToastType::Success,
                );
                self.input_buffer.clear();
                self.input_mode = InputMode::Normal;
                self.persist_active_table();
                self.sync_web_dashboard();
            }
            Err(err) => {
                self.set_toast(format!("Invalid price: {err}"), ToastType::Error);
            }
        }
    }

    // --- Settle & Print Bill ---

    pub fn prompt_settlement(&mut self) {
        let table = self.active_table();
        if table.items.is_empty() {
            self.set_toast(
                format!(
                    "{}: Order is empty! Add items before checkout.",
                    table.label
                ),
                ToastType::Error,
            );
            return;
        }
        self.input_mode = InputMode::SelectingPaymentMethod;
    }

    pub fn settle_and_print(
        &mut self,
        method: PaymentMethod,
    ) -> Result<Option<BillRecord>, DbError> {
        let table = self.active_table();
        if table.items.is_empty() {
            self.set_toast(
                format!(
                    "{}: Order is empty! Add items before checkout.",
                    table.label
                ),
                ToastType::Error,
            );
            return Ok(None);
        }

        let summary = table.summary_with_tax(
            self.config.tax.enable_gst,
            self.config.tax.cgst_rate_permille,
            self.config.tax.sgst_rate_permille,
        );
        let table_id = table.id.clone();
        let table_label = table.label.clone();

        match self.db.save_bill(&table_id, &table.items, &summary, method) {
            Ok(record) => {
                let msg = format!(
                    "✓ Bill #{} settled [{}] for {} ({})! Saved to receipt.txt",
                    record.id,
                    method.short_code(),
                    table_label,
                    format_paise(record.summary.total_paise)
                );

                // Add to recent bills history
                self.recent_bills.insert(0, record.clone());
                self.recent_bills.truncate(10);

                let _ = self.db.export_receipt_with_profile(
                    &record,
                    &self.config.dhaba.name,
                    &self.config.dhaba.address,
                    &self.config.dhaba.phone,
                    &self.config.dhaba.gstin,
                    &self.config.dhaba.tagline,
                );

                // Reset table
                let table = &mut self.tables[self.active_table_idx];
                table.items.clear();
                table.status = TableStatus::Vacant;
                table.opened_at = None;

                self.cart_state.select(None);
                self.active_pane = ActivePane::Menu;
                self.input_mode = InputMode::Normal;
                self.set_toast(msg, ToastType::Success);
                self.sync_web_dashboard();
                Ok(Some(record))
            }
            Err(err) => {
                tracing::error!(%err, "Error settling bill");
                self.set_toast(format!("Failed to settle: {err}"), ToastType::Error);
                self.input_mode = InputMode::Normal;
                Err(err)
            }
        }
    }

    // --- Daily Sales Closure Report (Z-Report) ---

    pub fn show_daily_report(&mut self) {
        let today = Local::now().format("%Y-%m-%d").to_string();
        match self.db.get_daily_report(&today) {
            Ok(report) => {
                let _ = self.db.export_daily_report(&report);
                self.daily_report = Some(report);
                self.input_mode = InputMode::ViewingDailyReport;
            }
            Err(err) => {
                tracing::error!(%err, "Failed to compute daily report");
                self.set_toast(
                    format!("Failed to generate report: {err}"),
                    ToastType::Error,
                );
            }
        }
    }

    pub fn close_daily_report(&mut self) {
        self.input_mode = InputMode::Normal;
    }

    // --- Bill History & Duplicate Receipt Viewer ---

    pub fn open_history(&mut self) {
        match self.db.get_recent_bills(50) {
            Ok(bills) => {
                self.history_bills = bills;
                self.history_selected_idx = 0;
                self.input_mode = InputMode::ViewingHistory;
            }
            Err(err) => {
                tracing::error!(%err, "Failed to load bill history");
                self.set_toast(
                    format!("Failed to load bill history: {err}"),
                    ToastType::Error,
                );
            }
        }
    }

    pub fn history_next(&mut self) {
        if !self.history_bills.is_empty()
            && self.history_selected_idx + 1 < self.history_bills.len()
        {
            self.history_selected_idx += 1;
        }
    }

    pub fn history_previous(&mut self) {
        if self.history_selected_idx > 0 {
            self.history_selected_idx -= 1;
        }
    }

    pub fn reprint_selected_bill(&mut self) {
        if let Some(bill) = self.history_bills.get(self.history_selected_idx) {
            match self.db.export_duplicate_receipt(bill) {
                Ok(_) => {
                    self.set_toast(
                        format!(
                            "✓ Reprinted duplicate receipt for Bill #{}! Saved to receipt.txt",
                            bill.id
                        ),
                        ToastType::Success,
                    );
                    self.input_mode = InputMode::Normal;
                }
                Err(err) => {
                    tracing::error!(%err, "Failed to reprint duplicate receipt");
                    self.set_toast(format!("Failed to reprint: {err}"), ToastType::Error);
                }
            }
        }
    }

    pub fn close_history(&mut self) {
        self.input_mode = InputMode::Normal;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn setup_test_app() -> App {
        let dir = tempdir().unwrap().keep();
        let db_path = dir.join("app_test.redb");
        let db = Database::open(&db_path).unwrap();
        App::new(db).unwrap()
    }

    #[test]
    fn test_app_add_item_by_code() {
        let mut app = setup_test_app();
        assert!(app.active_table().items.is_empty());

        // Add 101 (Dal Tadka)
        assert!(app.add_item_by_code("101"));
        assert_eq!(app.active_table().items.len(), 1);
        assert_eq!(app.active_table().items[0].name, "Dal Tadka");
        assert_eq!(app.active_table().items[0].quantity, 1);
        assert_eq!(app.active_table().status, TableStatus::Ordering);

        // Add 101 again -> increments quantity
        assert!(app.add_item_by_code("101"));
        assert_eq!(app.active_table().items.len(), 1);
        assert_eq!(app.active_table().items[0].quantity, 2);

        // Add non-existent code
        assert!(!app.add_item_by_code("999"));
    }

    #[test]
    fn test_table_switching() {
        let mut app = setup_test_app();
        assert_eq!(app.active_table().id, "T1");

        // Add item to T1
        app.add_item_by_code("101");
        assert_eq!(app.active_table().items.len(), 1);

        // Switch to T2
        app.next_table();
        assert_eq!(app.active_table().id, "T2");
        assert!(app.active_table().items.is_empty());

        // Add item to T2
        app.add_item_by_code("201");
        assert_eq!(app.active_table().items.len(), 1);
        assert_eq!(app.active_table().items[0].name, "Tandoori Roti");

        // Switch back to T1
        app.previous_table();
        assert_eq!(app.active_table().id, "T1");
        assert_eq!(app.active_table().items[0].name, "Dal Tadka");
    }

    #[test]
    fn test_dhaba_mutton_making_workflow() {
        let mut app = setup_test_app();

        // Customer brings 1kg mutton:
        app.input_buffer = "1/2kg Mutton Masala (Making)".to_string();
        app.commit_custom_name();
        assert_eq!(app.input_mode, InputMode::AddingCustomPrice);
        app.input_buffer = "180.00".to_string();
        app.commit_custom_price();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.active_table().items.len(), 1);
        assert_eq!(app.active_table().items[0].price_paise, 18000);

        // Dish 2: 1/2kg Mutton Fry (Making) at custom price ₹160.00
        app.input_buffer = "1/2kg Mutton Fry (Making)".to_string();
        app.commit_custom_name();
        app.input_buffer = "160".to_string();
        app.commit_custom_price();
        assert_eq!(app.active_table().items.len(), 2);
        assert_eq!(app.active_table().items[1].price_paise, 16000);

        // Add 6 Tandoori Rotis (Code 201)
        assert!(app.add_item_by_code("201"));
        app.active_table_mut().items.last_mut().unwrap().quantity = 6;

        // Alter price of Mutton Fry on the go to ₹170.00
        app.cart_state.select(Some(1));
        app.start_editing_selected_price();
        assert_eq!(app.input_mode, InputMode::EditingPrice);
        app.input_buffer = "170.00".to_string();
        app.commit_edited_price();
        assert_eq!(app.active_table().items[1].price_paise, 17000);

        // Verify summary
        let summary = app.active_table().summary();
        assert_eq!(summary.subtotal_paise, 44000);
        assert_eq!(summary.cgst_paise, 1100);
        assert_eq!(summary.sgst_paise, 1100);
        assert_eq!(summary.total_paise, 46200);

        // Settle & Print with UPI
        app.prompt_settlement();
        assert_eq!(app.input_mode, InputMode::SelectingPaymentMethod);
        let bill = app.settle_and_print(PaymentMethod::Upi).unwrap().unwrap();
        assert_eq!(bill.summary.total_paise, 46200);
        assert_eq!(bill.payment_method, PaymentMethod::Upi);
        assert!(app.active_table().items.is_empty());
        assert_eq!(app.active_table().status, TableStatus::Vacant);
        assert_eq!(app.input_mode, InputMode::Normal);
    }

    #[test]
    fn test_payment_methods_settlement() {
        let mut app = setup_test_app();
        assert!(app.add_item_by_code("101"));

        // Prompt settlement
        app.prompt_settlement();
        assert_eq!(app.input_mode, InputMode::SelectingPaymentMethod);

        // Settle with Cash
        let bill = app.settle_and_print(PaymentMethod::Cash).unwrap().unwrap();
        assert_eq!(bill.payment_method, PaymentMethod::Cash);
        assert_eq!(app.recent_bills[0].payment_method, PaymentMethod::Cash);
    }

    #[test]
    fn test_menu_search_and_category_filtering() {
        let mut app = setup_test_app();
        assert_eq!(app.filtered_menu().len(), app.menu.len());

        // Category filter: Breads
        app.selected_category = Some("Breads".to_string());
        let breads = app.filtered_menu();
        assert!(!breads.is_empty());
        for item in &breads {
            assert_eq!(item.category, "Breads");
        }

        // Search query: "tandoori"
        app.search_query = "tandoori".to_string();
        let roti_items = app.filtered_menu();
        assert_eq!(roti_items.len(), 1);
        assert_eq!(roti_items[0].name, "Tandoori Roti");

        // Clear filter
        app.clear_search_and_filter();
        assert_eq!(app.filtered_menu().len(), app.menu.len());

        // Cycle categories
        let orig_cat = app.selected_category.clone();
        app.cycle_category();
        assert_ne!(app.selected_category, orig_cat);
    }

    #[test]
    fn test_daily_report_workflow() {
        let mut app = setup_test_app();
        assert!(app.add_item_by_code("101"));
        let _ = app.settle_and_print(PaymentMethod::Cash);

        app.show_daily_report();
        assert_eq!(app.input_mode, InputMode::ViewingDailyReport);
        let report = app.daily_report.as_ref().unwrap();
        assert_eq!(report.total_bills, 1);
        assert_eq!(report.total_items_sold, 1);

        app.close_daily_report();
        assert_eq!(app.input_mode, InputMode::Normal);
    }

    #[test]
    fn test_history_and_duplicate_reprint() {
        let mut app = setup_test_app();
        assert!(app.add_item_by_code("101"));
        let settled_bill = app.settle_and_print(PaymentMethod::Cash).unwrap().unwrap();

        // Open history
        app.open_history();
        assert_eq!(app.input_mode, InputMode::ViewingHistory);
        assert_eq!(app.history_bills.len(), 1);
        assert_eq!(app.history_bills[0].id, settled_bill.id);

        // Reprint
        app.reprint_selected_bill();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.toast.as_ref().unwrap().0.contains("Reprinted"));
    }

    #[test]
    fn test_custom_config_app() {
        let dir = tempdir().unwrap().keep();
        let db_path = dir.join("app_cfg_test.redb");
        let db = Database::open(&db_path).unwrap();

        let mut cfg = AppConfig::default();
        cfg.dhaba.name = "PIND BALLUCHI".to_string();
        cfg.tax.enable_gst = false; // Zero tax mode
        cfg.tables.count = 4;
        cfg.tables.custom_labels = vec![
            "Khat 1".to_string(),
            "Khat 2".to_string(),
            "Garden 1".to_string(),
        ];

        let mut app = App::with_config(db, cfg).unwrap();
        assert_eq!(app.config.dhaba.name, "PIND BALLUCHI");
        // 3 custom tables + 1 Parcel = 4
        assert_eq!(app.tables.len(), 4);
        assert_eq!(app.tables[0].label, "Khat 1");
        assert_eq!(app.tables[2].label, "Garden 1");

        // Test zero-tax calculation
        assert!(app.add_item_by_code("101"));
        let bill = app.settle_and_print(PaymentMethod::Cash).unwrap().unwrap();
        assert_eq!(bill.summary.cgst_paise, 0);
        assert_eq!(bill.summary.sgst_paise, 0);
        assert_eq!(bill.summary.total_paise, bill.summary.subtotal_paise);
    }

    #[test]
    fn test_quit_confirmation_and_active_order_persistence() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("persist_test.redb");

        let mut cfg = AppConfig::default();
        cfg.web.enabled = false;

        {
            let db = Database::open(&db_path).unwrap();
            let mut app = App::with_config(db, cfg.clone()).unwrap();

            // Idle quit proceeds immediately
            app.request_quit();
            assert!(app.should_quit);
            app.should_quit = false;

            // Active order on T1 and T2 triggers ConfirmQuit
            assert!(app.add_item_by_code("101"));
            app.next_table();
            assert!(app.add_item_by_code("201"));
            app.request_quit();
            assert!(!app.should_quit);
            assert_eq!(app.input_mode, InputMode::ConfirmQuit);

            app.cancel_quit();
            assert_eq!(app.input_mode, InputMode::Normal);

            app.request_quit();
            app.confirm_quit();
            assert!(app.should_quit);
        }

        // Reopen DB and verify active orders on T1 and T2 are restored, then cleared on settle
        {
            let db = Database::open(&db_path).unwrap();
            let mut app = App::with_config(db, cfg.clone()).unwrap();
            assert_eq!(app.active_table().items.len(), 1);
            assert_eq!(app.active_table().items[0].code, "101");
            assert_eq!(app.active_table().status, TableStatus::Ordering);
            assert_eq!(app.tables[1].items.len(), 1);
            assert_eq!(app.tables[1].items[0].code, "201");

            let _ = app.settle_and_print(PaymentMethod::Cash).unwrap().unwrap();
            assert!(app.active_table().items.is_empty());
        }

        // Reopen again after settle: T1 stays vacant, T2 keeps its unsettled order
        let db = Database::open(&db_path).unwrap();
        let app = App::with_config(db, cfg).unwrap();
        assert!(app.active_table().items.is_empty());
        assert_eq!(app.active_table().status, TableStatus::Vacant);
        assert_eq!(app.tables[1].items.len(), 1);
        assert_eq!(app.tables[1].items[0].code, "201");
    }

    #[test]
    fn test_confirm_quit_aborts_on_persistence_failure() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("quit_abort.redb");
        let db = Database::open(&db_path).unwrap();

        let mut cfg = AppConfig::default();
        cfg.web.enabled = false;

        let mut app = App::with_config(db, cfg).unwrap();
        assert!(app.add_item_by_code("101"));
        app.request_quit();
        assert_eq!(app.input_mode, InputMode::ConfirmQuit);

        app.simulate_active_save_error = true;
        app.confirm_quit();

        assert!(!app.should_quit);
        assert_eq!(app.input_mode, InputMode::ConfirmQuit);
        let (_, _, toast_type) = app.toast.as_ref().unwrap();
        assert_eq!(*toast_type, ToastType::Error);
    }
}
