use crate::models::{
    format_paise, format_paise_u64, truncate_chars, BillRecord, BillSummary, CartItem, DailyReport,
    MenuItem, PaymentMethod, TableOrder, TableStatus,
};
use chrono::Local;
use redb::{
    Database as RedbDatabase, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    TableDefinition,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

pub const MENU_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("menu_items");
pub const BILLS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("bills");
pub const META_TABLE: TableDefinition<&str, u64> = TableDefinition::new("metadata");
pub const ACTIVE_TABLES_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("active_tables");

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}.{}", std::process::id(), nanos)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn copy_and_sync(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    let mut reader = File::open(src)?;
    let expected_len = reader.metadata()?.len();
    let mut writer = File::create(dst)?;
    let copied = std::io::copy(&mut reader, &mut writer)?;
    if copied != expected_len {
        return Err(std::io::Error::other(format!(
            "Copied byte count mismatch for {}: expected {expected_len}, wrote {copied}",
            dst.display()
        )));
    }
    writer.sync_all()
}

fn sync_parent_dir(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[derive(Error, Debug)]
pub enum DbError {
    #[error("Database error: {0}")]
    Redb(#[from] Box<redb::Error>),
    #[error("Transaction error: {0}")]
    Transaction(#[from] Box<redb::TransactionError>),
    #[error("Table error: {0}")]
    Table(#[from] Box<redb::TableError>),
    #[error("Database open error: {0}")]
    DatabaseError(#[from] Box<redb::DatabaseError>),
    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Storage error: {0}")]
    Storage(#[from] Box<redb::StorageError>),
    #[error("Commit error: {0}")]
    Commit(#[from] Box<redb::CommitError>),
    #[error("Database migration error: {0}")]
    Migration(String),
    #[error("Database integrity error: {0}")]
    Integrity(String),
}

impl From<redb::Error> for DbError {
    fn from(err: redb::Error) -> Self {
        DbError::Redb(Box::new(err))
    }
}

impl From<redb::TransactionError> for DbError {
    fn from(err: redb::TransactionError) -> Self {
        DbError::Transaction(Box::new(err))
    }
}

impl From<redb::TableError> for DbError {
    fn from(err: redb::TableError) -> Self {
        DbError::Table(Box::new(err))
    }
}

impl From<redb::DatabaseError> for DbError {
    fn from(err: redb::DatabaseError) -> Self {
        DbError::DatabaseError(Box::new(err))
    }
}

impl From<redb::StorageError> for DbError {
    fn from(err: redb::StorageError) -> Self {
        DbError::Storage(Box::new(err))
    }
}

impl From<redb::CommitError> for DbError {
    fn from(err: redb::CommitError) -> Self {
        DbError::Commit(Box::new(err))
    }
}

#[derive(Clone)]
pub struct Database {
    db: Arc<RedbDatabase>,
    base_dir: PathBuf,
}

impl Database {
    /// Opens or creates the redb database at the specified path.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, DbError> {
        let path_ref = path.as_ref();
        let base_dir = match path_ref.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };

        if let Some(parent) = path_ref.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let db = if path_ref.exists() {
            tracing::info!(path = %path_ref.display(), "Opening existing redb database");
            match RedbDatabase::open(path_ref) {
                Ok(db) => db,
                Err(redb::DatabaseError::UpgradeRequired(2)) => {
                    tracing::info!(
                        path = %path_ref.display(),
                        "Detected legacy redb v2 database format; performing automatic migration to v4"
                    );
                    Self::migrate_v2_to_v4(path_ref)?;
                    RedbDatabase::open(path_ref)?
                }
                Err(err) => return Err(DbError::DatabaseError(Box::new(err))),
            }
        } else {
            tracing::info!(path = %path_ref.display(), "Creating new redb database");
            RedbDatabase::create(path_ref)?
        };

        let db_instance = Self {
            db: Arc::new(db),
            base_dir,
        };

        // Initialize tables and seed default menu if empty
        db_instance.init_tables_and_seeds()?;

        Ok(db_instance)
    }

    /// Automatically migrates a legacy redb v2 database file to redb v4.
    ///
    /// The migration preserves:
    /// - `menu_items`: catalog dishes and custom charges
    /// - `bills`: all historical settled invoices
    /// - `metadata`: the sequential bill numbering counter (`next_bill_id`)
    ///
    /// A length-verified copy is written to `<path>.v2.bak` (preserving any prior backup)
    /// before reading, and the active path is replaced atomically in one rename.
    pub fn migrate_v2_to_v4<P: AsRef<Path>>(path: P) -> Result<(), DbError> {
        let path_ref = path.as_ref();
        let suffix = unique_suffix();

        let primary_backup_path = append_suffix(path_ref, ".v2.bak");
        let backup_target = if primary_backup_path.exists() {
            append_suffix(path_ref, &format!(".v2.bak.{suffix}"))
        } else {
            primary_backup_path
        };

        // Step 1: Create a durable backup copy before opening the legacy database,
        // so the original file is never mutated in place before a backup exists.
        let backup_tmp_path = append_suffix(path_ref, &format!(".v2.bak.tmp.{suffix}"));
        let mut backup_tmp_guard = TempFileGuard::new(backup_tmp_path.clone());
        copy_and_sync(path_ref, &backup_tmp_path)?;
        fs::rename(&backup_tmp_path, &backup_target)?;
        sync_parent_dir(&backup_target)?;
        backup_tmp_guard.disarm();

        // Read from a disposable copy so neither the live file nor the permanent backup is altered.
        let read_copy_path = append_suffix(path_ref, &format!(".v2.read.{suffix}"));
        let _read_copy_guard = TempFileGuard::new(read_copy_path.clone());
        copy_and_sync(path_ref, &read_copy_path)?;

        let staging_path = append_suffix(path_ref, &format!(".migrating.{suffix}"));
        let mut staging_guard = TempFileGuard::new(staging_path.clone());

        // Step 2: Open the isolated legacy v2 copy and extract all data.
        const LEGACY_MENU_TABLE: redb_legacy::TableDefinition<&str, &[u8]> =
            redb_legacy::TableDefinition::new("menu_items");
        const LEGACY_BILLS_TABLE: redb_legacy::TableDefinition<u64, &[u8]> =
            redb_legacy::TableDefinition::new("bills");
        const LEGACY_META_TABLE: redb_legacy::TableDefinition<&str, u64> =
            redb_legacy::TableDefinition::new("metadata");

        let legacy_db = redb_legacy::Database::open(&read_copy_path)
            .map_err(|e| DbError::Migration(format!("Failed to open legacy v2 database: {e}")))?;

        let legacy_read_txn = legacy_db
            .begin_read()
            .map_err(|e| DbError::Migration(format!("Failed to begin legacy read txn: {e}")))?;

        let mut menu_items: Vec<(String, Vec<u8>)> = Vec::new();
        if let Ok(table) = legacy_read_txn.open_table(LEGACY_MENU_TABLE) {
            use redb_legacy::ReadableTable;
            let rows = table.iter().map_err(|e| {
                DbError::Migration(format!("Failed to iter legacy menu table: {e}"))
            })?;
            for row in rows {
                let (k, v) = row.map_err(|e| {
                    DbError::Migration(format!("Error reading legacy menu row: {e}"))
                })?;
                menu_items.push((k.value().to_string(), v.value().to_vec()));
            }
        }

        let mut bills: Vec<(u64, Vec<u8>)> = Vec::new();
        if let Ok(table) = legacy_read_txn.open_table(LEGACY_BILLS_TABLE) {
            use redb_legacy::ReadableTable;
            let rows = table.iter().map_err(|e| {
                DbError::Migration(format!("Failed to iter legacy bills table: {e}"))
            })?;
            for row in rows {
                let (k, v) = row.map_err(|e| {
                    DbError::Migration(format!("Error reading legacy bill row: {e}"))
                })?;
                bills.push((k.value(), v.value().to_vec()));
            }
        }

        let mut metadata: Vec<(String, u64)> = Vec::new();
        if let Ok(table) = legacy_read_txn.open_table(LEGACY_META_TABLE) {
            use redb_legacy::ReadableTable;
            let rows = table.iter().map_err(|e| {
                DbError::Migration(format!("Failed to iter legacy meta table: {e}"))
            })?;
            for row in rows {
                let (k, v) = row.map_err(|e| {
                    DbError::Migration(format!("Error reading legacy meta row: {e}"))
                })?;
                metadata.push((k.value().to_string(), v.value()));
            }
        }

        // Release file handles before cleaning up the disposable read copy.
        drop(legacy_read_txn);
        drop(legacy_db);

        // Step 3: Populate and flush the new redb v4 staging file.
        {
            let v4_db = RedbDatabase::create(&staging_path)?;
            let write_txn = v4_db.begin_write()?;
            {
                let mut menu_table = write_txn.open_table(MENU_TABLE)?;
                for (k, v) in &menu_items {
                    menu_table.insert(k.as_str(), v.as_slice())?;
                }

                let mut bills_table = write_txn.open_table(BILLS_TABLE)?;
                for (k, v) in &bills {
                    bills_table.insert(*k, v.as_slice())?;
                }

                let mut meta_table = write_txn.open_table(META_TABLE)?;
                for (k, v) in &metadata {
                    meta_table.insert(k.as_str(), *v)?;
                }
            }
            write_txn.commit()?;
        }
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&staging_path)?
            .sync_all()?;

        // Step 4: Atomically replace the active path with the staged v4 database in one rename,
        // leaving zero window where the active database file does not exist.
        fs::rename(&staging_path, path_ref)?;
        sync_parent_dir(path_ref)?;
        staging_guard.disarm();

        tracing::info!(
            path = %path_ref.display(),
            backup = %backup_target.display(),
            menu_count = menu_items.len(),
            bills_count = bills.len(),
            meta_count = metadata.len(),
            "Successfully completed redb v2 to v4 migration"
        );

        Ok(())
    }

    fn next_available_bill_id(
        meta_table: &redb::Table<&str, u64>,
        bills_table: &redb::Table<u64, &[u8]>,
    ) -> Result<u64, DbError> {
        let meta_next = meta_table.get("next_bill_id")?.map(|v| v.value());
        let max_existing = bills_table.last()?.map(|(k, _)| k.value());
        let min_safe = match max_existing {
            Some(max_id) => max_id
                .checked_add(1)
                .ok_or_else(|| DbError::Integrity("Bill ID counter overflow".to_string()))?,
            None => 101,
        };
        Ok(match meta_next {
            Some(id) => id.max(min_safe),
            None => min_safe,
        })
    }

    /// Initializes tables and seeds default items if menu is empty.
    fn init_tables_and_seeds(&self) -> Result<(), DbError> {
        let write_txn = self.db.begin_write()?;
        let is_menu_empty = {
            let menu_table = write_txn.open_table(MENU_TABLE)?;
            let mut meta_table = write_txn.open_table(META_TABLE)?;
            let bills_table = write_txn.open_table(BILLS_TABLE)?;
            let _active_tables = write_txn.open_table(ACTIVE_TABLES_TABLE)?;

            let safe_next = Self::next_available_bill_id(&meta_table, &bills_table)?;
            let current_meta = meta_table.get("next_bill_id")?.map(|v| v.value());
            if current_meta != Some(safe_next) {
                meta_table.insert("next_bill_id", safe_next)?;
                tracing::info!(
                    next_bill_id = safe_next,
                    "Initialized/repaired next_bill_id counter"
                );
            }

            menu_table.is_empty()?
        };

        if is_menu_empty {
            tracing::info!("Seeding initial dhaba menu catalog into redb");
            let mut menu_table = write_txn.open_table(MENU_TABLE)?;
            let seeds = Self::default_seeds();
            for item in seeds {
                let serialized = serde_json::to_vec(&item)?;
                menu_table.insert(item.code.as_str(), serialized.as_slice())?;
            }
        }

        write_txn.commit()?;
        Ok(())
    }

    /// Default seed data representing typical North/West Indian dhaba offerings,
    /// including customer-supplied meat/fish cooking ("Making Charges").
    pub fn default_seeds() -> Vec<MenuItem> {
        vec![
            // Mains
            MenuItem::new("101", "Dal Tadka", "Mains", 13000),
            MenuItem::new("102", "Dal Makhani", "Mains", 16000),
            MenuItem::new("103", "Paneer Butter Masala", "Mains", 21000),
            MenuItem::new("104", "Kadhai Paneer", "Mains", 22000),
            MenuItem::new("105", "Palak Paneer", "Mains", 20000),
            MenuItem::new("106", "Sev Tamatar", "Mains", 14000),
            MenuItem::new("107", "Chana Masala", "Mains", 15000),
            MenuItem::new("108", "Egg Curry (2 Eggs)", "Mains", 13000),
            MenuItem::new("109", "Chicken Masala Dhaba Style", "Mains", 24000),
            MenuItem::new("110", "Dhaba Mutton Handi", "Mains", 32000),
            // Breads
            MenuItem::new("201", "Tandoori Roti", "Breads", 1500),
            MenuItem::new("202", "Butter Roti", "Breads", 2000),
            MenuItem::new("203", "Plain Naan", "Breads", 3500),
            MenuItem::new("204", "Butter Naan", "Breads", 4500),
            MenuItem::new("205", "Garlic Naan", "Breads", 6000),
            MenuItem::new("206", "Laccha Paratha", "Breads", 5000),
            // Rice & Biryani
            MenuItem::new("301", "Steamed Basmati Rice", "Rice", 10000),
            MenuItem::new("302", "Jeera Rice", "Rice", 12000),
            MenuItem::new("303", "Veg Pulao", "Rice", 15000),
            MenuItem::new("304", "Veg Dum Biryani", "Rice", 19000),
            MenuItem::new("305", "Chicken Dum Biryani", "Rice", 25000),
            // Making Charges (Customer-supplied raw meat/poultry)
            MenuItem::new("401", "Mutton Making (1/2 kg)", "Making Chg", 18000),
            MenuItem::new("402", "Mutton Making (1 kg)", "Making Chg", 32000),
            MenuItem::new("403", "Chicken Making (1/2 kg)", "Making Chg", 13000),
            MenuItem::new("404", "Chicken Making (1 kg)", "Making Chg", 24000),
            MenuItem::new("405", "Fish Making (1 kg)", "Making Chg", 20000),
            MenuItem::new("406", "Custom Cooking Chg", "Making Chg", 10000),
            // Beverages & Sides
            MenuItem::new("501", "Sweet Lassi", "Beverages", 6000),
            MenuItem::new("502", "Chaas / Buttermilk", "Beverages", 3000),
            MenuItem::new("503", "Special Masala Chai", "Beverages", 2000),
            MenuItem::new("504", "Roasted Papad", "Sides", 1500),
            MenuItem::new("505", "Masala Papad", "Sides", 3500),
            MenuItem::new("506", "Green Salad", "Sides", 4000),
        ]
    }

    /// Retrieves all menu items ordered by code.
    pub fn get_menu(&self) -> Result<Vec<MenuItem>, DbError> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(MENU_TABLE)?;

        let mut items = Vec::new();
        for row in table.iter()? {
            let (_key, val) = row?;
            let item: MenuItem = serde_json::from_slice(val.value())?;
            items.push(item);
        }

        items.sort_by(|a, b| a.code.cmp(&b.code));
        Ok(items)
    }

    /// Retrieves the most recent N bills from the database.
    pub fn get_recent_bills(&self, limit: usize) -> Result<Vec<BillRecord>, DbError> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(BILLS_TABLE)?;

        let mut bills = Vec::new();
        for row in table.iter()? {
            let (_key, val) = row?;
            let record: BillRecord = serde_json::from_slice(val.value())?;
            bills.push(record);
        }

        bills.sort_by_key(|a| std::cmp::Reverse(a.id));
        bills.truncate(limit);
        Ok(bills)
    }

    /// Aggregates all bills for a specific date (format "YYYY-MM-DD") into a DailyReport.
    pub fn get_daily_report(&self, date_prefix: &str) -> Result<DailyReport, DbError> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(BILLS_TABLE)?;

        let mut total_bills = 0;
        let mut total_items_sold = 0;
        let mut subtotal_paise: u64 = 0;
        let mut cgst_paise: u64 = 0;
        let mut sgst_paise: u64 = 0;
        let mut grand_total_paise: u64 = 0;
        let mut dine_in_bills = 0;
        let mut dine_in_total_paise: u64 = 0;
        let mut parcel_bills = 0;
        let mut parcel_total_paise: u64 = 0;
        let mut item_counter: HashMap<String, (u32, u64)> = HashMap::new();

        for row in table.iter()? {
            let (_key, val) = row?;
            let record: BillRecord = serde_json::from_slice(val.value())?;
            if record.timestamp.starts_with(date_prefix) {
                total_bills += 1;
                total_items_sold += record.summary.total_items;
                subtotal_paise += record.summary.subtotal_paise as u64;
                cgst_paise += record.summary.cgst_paise as u64;
                sgst_paise += record.summary.sgst_paise as u64;
                let bill_total = record.summary.total_paise as u64;
                grand_total_paise += bill_total;

                if record.table_id.starts_with('P')
                    || record.table_id.to_lowercase().contains("parcel")
                {
                    parcel_bills += 1;
                    parcel_total_paise += bill_total;
                } else {
                    dine_in_bills += 1;
                    dine_in_total_paise += bill_total;
                }

                for it in &record.items {
                    let entry = item_counter.entry(it.name.clone()).or_insert((0, 0));
                    entry.0 += it.quantity;
                    entry.1 += it.line_total_paise() as u64;
                }
            }
        }

        let mut top_items: Vec<(String, u32, u64)> = item_counter
            .into_iter()
            .map(|(name, (qty, total))| (name, qty, total))
            .collect();
        top_items.sort_by_key(|a| std::cmp::Reverse(a.1)); // Sort by quantity descending

        Ok(DailyReport {
            date: date_prefix.to_string(),
            total_bills,
            total_items_sold,
            subtotal_paise,
            cgst_paise,
            sgst_paise,
            grand_total_paise,
            dine_in_bills,
            dine_in_total_paise,
            parcel_bills,
            parcel_total_paise,
            top_items,
        })
    }

    /// Exports a printable day-end closure slip (Z-Report) to `daily_report.txt` and `receipts/daily_report_<date>.txt`.
    pub fn export_daily_report(&self, report: &DailyReport) -> Result<String, std::io::Error> {
        let mut buffer = String::new();
        buffer.push_str("============================================================\n");
        buffer.push_str("          DHABA TUI — DAILY CLOSURE / Z-REPORT              \n");
        buffer.push_str("============================================================\n");
        buffer.push_str(&format!(
            "Date: {:<20} Generated: {}\n",
            report.date,
            Local::now().format("%Y-%m-%d %H:%M:%S")
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "Total Invoices Settled: {:>36}\n",
            report.total_bills
        ));
        buffer.push_str(&format!(
            "Total Items Prepared:   {:>36}\n",
            report.total_items_sold
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "Dine-In Sales ({} bills): {:>34}\n",
            report.dine_in_bills,
            format_paise_u64(report.dine_in_total_paise)
        ));
        buffer.push_str(&format!(
            "Parcel Sales  ({} bills): {:>34}\n",
            report.parcel_bills,
            format_paise_u64(report.parcel_total_paise)
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "Gross Subtotal:         {:>36}\n",
            format_paise_u64(report.subtotal_paise)
        ));
        buffer.push_str(&format!(
            "CGST (2.5%):            {:>36}\n",
            format_paise_u64(report.cgst_paise)
        ));
        buffer.push_str(&format!(
            "SGST (2.5%):            {:>36}\n",
            format_paise_u64(report.sgst_paise)
        ));
        buffer.push_str("============================================================\n");
        buffer.push_str(&format!(
            "GRAND TOTAL REVENUE:    {:>36}\n",
            format_paise_u64(report.grand_total_paise)
        ));
        buffer.push_str("============================================================\n");
        buffer.push_str("TOP SELLING DISHES (BY VOLUME):\n");
        buffer.push_str("Item                            Qty                 Revenue\n");
        buffer.push_str("------------------------------------------------------------\n");
        for (name, qty, total) in report.top_items.iter().take(10) {
            let item_display = truncate_chars(name, 30);
            buffer.push_str(&format!(
                "{:<30} {:>3} {:>24}\n",
                item_display,
                qty,
                format_paise_u64(*total)
            ));
        }
        buffer.push_str("============================================================\n");
        buffer.push_str("               SHIFT CLOSED & RECONCILED                    \n");
        buffer.push_str("============================================================\n");

        let latest_path = self.base_dir.join("daily_report.txt");
        let mut file = File::create(&latest_path)?;
        file.write_all(buffer.as_bytes())?;

        let receipts_dir = self.base_dir.join("receipts");
        let _ = fs::create_dir_all(&receipts_dir);
        let archive_path = receipts_dir.join(format!("daily_report_{}.txt", report.date));
        if let Ok(mut archive_file) = File::create(&archive_path) {
            let _ = archive_file.write_all(buffer.as_bytes());
        }

        tracing::info!(path = %latest_path.display(), "Exported daily closure report");
        Ok(buffer)
    }

    /// Persists or clears an active table's unsettled order in `redb`.
    pub fn save_active_table(&self, table: &TableOrder) -> Result<(), DbError> {
        let write_txn = self.db.begin_write()?;
        {
            let mut active_table = write_txn.open_table(ACTIVE_TABLES_TABLE)?;
            if table.items.is_empty() && table.status == TableStatus::Vacant {
                active_table.remove(table.id.as_str())?;
            } else {
                let serialized = serde_json::to_vec(table)?;
                active_table.insert(table.id.as_str(), serialized.as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Loads all persisted unsettled table orders from `redb`, skipping any corrupted rows.
    pub fn load_active_tables(&self) -> Result<Vec<TableOrder>, DbError> {
        let read_txn = self.db.begin_read()?;
        let table = match read_txn.open_table(ACTIVE_TABLES_TABLE) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut active = Vec::new();
        for row in table.iter()? {
            let (key, val) = row?;
            match serde_json::from_slice::<TableOrder>(val.value()) {
                Ok(order) => active.push(order),
                Err(err) => {
                    tracing::error!(
                        table_id = key.value(),
                        %err,
                        "Skipping corrupted active table record during restore"
                    );
                }
            }
        }
        Ok(active)
    }

    /// Atomically records a finalized bill into `redb`, clears any persisted active order
    /// for `table_id`, and exports a receipt file.
    pub fn save_bill(
        &self,
        table_id: &str,
        items: &[CartItem],
        summary: &BillSummary,
        payment_method: PaymentMethod,
    ) -> Result<BillRecord, DbError> {
        let write_txn = self.db.begin_write()?;
        let bill_id;
        let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

        {
            let mut meta_table = write_txn.open_table(META_TABLE)?;
            let mut bills_table = write_txn.open_table(BILLS_TABLE)?;
            bill_id = Self::next_available_bill_id(&meta_table, &bills_table)?;
            if bills_table.get(bill_id)?.is_some() {
                return Err(DbError::Integrity(format!(
                    "Refusing to overwrite existing bill #{bill_id}"
                )));
            }

            let next_id = bill_id
                .checked_add(1)
                .ok_or_else(|| DbError::Integrity("Bill ID counter overflow".to_string()))?;
            meta_table.insert("next_bill_id", next_id)?;

            let record = BillRecord {
                id: bill_id,
                table_id: table_id.to_string(),
                timestamp: timestamp.clone(),
                items: items.to_vec(),
                summary: summary.clone(),
                payment_method,
            };

            let serialized = serde_json::to_vec(&record)?;
            bills_table.insert(bill_id, serialized.as_slice())?;

            let mut active_tables = write_txn.open_table(ACTIVE_TABLES_TABLE)?;
            active_tables.remove(table_id)?;
        }

        write_txn.commit()?;
        tracing::info!(
            bill_id,
            table = table_id,
            payment = payment_method.as_str(),
            total = format_paise(summary.total_paise),
            "Bill committed to redb"
        );

        let record = BillRecord {
            id: bill_id,
            table_id: table_id.to_string(),
            timestamp,
            items: items.to_vec(),
            summary: summary.clone(),
            payment_method,
        };

        // Export physical receipt files
        if let Err(err) = self.export_receipt(&record) {
            tracing::error!(bill_id, %err, "Failed to export receipt file");
        }

        Ok(record)
    }

    /// Exports an itemized text receipt to `receipt.txt` (latest)
    /// and archives a copy to `receipts/bill_{id}.txt`.
    pub fn export_receipt(&self, bill: &BillRecord) -> Result<String, std::io::Error> {
        self.export_receipt_with_profile(
            bill,
            "DHABA TUI",
            "National Highway Eatery",
            "+91 98765 43210",
            "27AAAAA0000A1Z5",
            "Thank You! Visit Again!",
        )
    }

    /// Exports an itemized text receipt using custom dhaba profile details.
    pub fn export_receipt_with_profile(
        &self,
        bill: &BillRecord,
        name: &str,
        address: &str,
        phone: &str,
        gstin: &str,
        tagline: &str,
    ) -> Result<String, std::io::Error> {
        let mut buffer = String::new();
        buffer.push_str("============================================================\n");
        let centered_name = format!("{:^60}\n", name);
        buffer.push_str(&centered_name);
        buffer.push_str(&format!("{:^60}\n", address));
        buffer.push_str(&format!(
            "{:^60}\n",
            format!("Tel: {phone} • GSTIN: {gstin}")
        ));
        buffer.push_str("============================================================\n");
        buffer.push_str(&format!(
            "Bill No: #{:<16} Table: {:<8} Date: {}\n",
            bill.id, bill.table_id, bill.timestamp
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str("Item                            Qty    Price        Total\n");
        buffer.push_str("------------------------------------------------------------\n");

        for item in &bill.items {
            let item_display = if item.is_custom {
                format!("* {}", item.name)
            } else {
                item.name.clone()
            };
            buffer.push_str(&format!(
                "{:<30} {:>3} {:>8} {:>12}\n",
                truncate_chars(&item_display, 30),
                item.quantity,
                format_paise(item.price_paise),
                format_paise(item.line_total_paise())
            ));
        }

        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "Total Items: {} ({} lines)\n",
            bill.summary.total_items, bill.summary.total_lines
        ));
        buffer.push_str(&format!(
            "Subtotal:                                       {:>12}\n",
            format_paise(bill.summary.subtotal_paise)
        ));
        buffer.push_str(&format!(
            "CGST:                                           {:>12}\n",
            format_paise(bill.summary.cgst_paise)
        ));
        buffer.push_str(&format!(
            "SGST:                                           {:>12}\n",
            format_paise(bill.summary.sgst_paise)
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "GRAND TOTAL:                                    {:>12}\n",
            format_paise(bill.summary.total_paise)
        ));
        buffer.push_str(&format!(
            "Payment Mode:                                   {:>12}\n",
            bill.payment_method.as_str()
        ));
        buffer.push_str("============================================================\n");
        buffer.push_str(&format!("{:^60}\n", tagline));
        buffer.push_str("============================================================\n");

        // Write to latest receipt.txt
        let latest_path = self.base_dir.join("receipt.txt");
        let mut file = File::create(&latest_path)?;
        file.write_all(buffer.as_bytes())?;

        // Archive into receipts/ directory
        let receipts_dir = self.base_dir.join("receipts");
        let _ = fs::create_dir_all(&receipts_dir);
        let archive_path = receipts_dir.join(format!("bill_{}.txt", bill.id));
        if let Ok(mut archive_file) = File::create(&archive_path) {
            let _ = archive_file.write_all(buffer.as_bytes());
        }

        tracing::info!(path = %latest_path.display(), "Exported latest receipt");
        Ok(buffer)
    }

    /// Exports an itemized text receipt marked as a duplicate to `receipt.txt`.
    pub fn export_duplicate_receipt(&self, bill: &BillRecord) -> Result<String, std::io::Error> {
        let mut buffer = String::new();
        buffer.push_str("============================================================\n");
        buffer.push_str("          DHABA TUI BILL — *** DUPLICATE RECEIPT ***        \n");
        buffer.push_str("============================================================\n");
        buffer.push_str(&format!(
            "Bill No: #{:<16} Table: {:<8} Date: {}\n",
            bill.id, bill.table_id, bill.timestamp
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str("Item                            Qty    Price        Total\n");
        buffer.push_str("------------------------------------------------------------\n");

        for item in &bill.items {
            let item_display = if item.is_custom {
                format!("* {}", item.name)
            } else {
                item.name.clone()
            };
            buffer.push_str(&format!(
                "{:<30} {:>3} {:>8} {:>12}\n",
                truncate_chars(&item_display, 30),
                item.quantity,
                format_paise(item.price_paise),
                format_paise(item.line_total_paise())
            ));
        }

        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "Total Items: {} ({} lines)\n",
            bill.summary.total_items, bill.summary.total_lines
        ));
        buffer.push_str(&format!(
            "Subtotal:                                       {:>12}\n",
            format_paise(bill.summary.subtotal_paise)
        ));
        buffer.push_str(&format!(
            "CGST (2.5%):                                    {:>12}\n",
            format_paise(bill.summary.cgst_paise)
        ));
        buffer.push_str(&format!(
            "SGST (2.5%):                                    {:>12}\n",
            format_paise(bill.summary.sgst_paise)
        ));
        buffer.push_str("------------------------------------------------------------\n");
        buffer.push_str(&format!(
            "GRAND TOTAL:                                    {:>12}\n",
            format_paise(bill.summary.total_paise)
        ));
        buffer.push_str("============================================================\n");
        buffer.push_str("           *** DUPLICATE COPY / REPRINT ***                 \n");
        buffer.push_str("============================================================\n");

        let latest_path = self.base_dir.join("receipt.txt");
        let mut file = File::create(&latest_path)?;
        file.write_all(buffer.as_bytes())?;

        tracing::info!(bill_id = bill.id, "Exported duplicate receipt");
        Ok(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_db_initialization_and_seed() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let db = Database::open(&db_path).unwrap();

        let menu = db.get_menu().unwrap();
        assert!(!menu.is_empty());
        assert!(menu
            .iter()
            .any(|m| m.code == "101" && m.name == "Dal Tadka"));
        assert!(menu
            .iter()
            .any(|m| m.code == "401" && m.name.contains("Mutton Making")));
    }

    #[test]
    fn test_save_bill_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_bill.redb");
        let db = Database::open(&db_path).unwrap();

        let items = vec![
            CartItem {
                code: "401".to_string(),
                name: "1/2kg Mutton Masala (Making)".to_string(),
                price_paise: 18000,
                quantity: 1,
                is_custom: true,
            },
            CartItem {
                code: "201".to_string(),
                name: "Tandoori Roti".to_string(),
                price_paise: 1500,
                quantity: 4,
                is_custom: false,
            },
        ];

        let summary = BillSummary::calculate(&items);
        let bill = db
            .save_bill("T1", &items, &summary, PaymentMethod::Upi)
            .unwrap();

        assert_eq!(bill.id, 101);
        assert_eq!(bill.table_id, "T1");
        assert_eq!(bill.summary.subtotal_paise, 24000); // 18000 + 4*1500 = 24000
        assert_eq!(bill.items.len(), 2);
        assert_eq!(bill.payment_method, PaymentMethod::Upi);

        // Second bill should have incremented ID
        let bill2 = db
            .save_bill("T2", &items, &summary, PaymentMethod::Cash)
            .unwrap();
        assert_eq!(bill2.id, 102);
        assert_eq!(bill2.table_id, "T2");
        assert_eq!(bill2.payment_method, PaymentMethod::Cash);

        // Check receipt file creation
        let receipt_path = dir.path().join("receipt.txt");
        assert!(receipt_path.exists());

        // Test duplicate receipt reprint
        let dup = db.export_duplicate_receipt(&bill).unwrap();
        assert!(dup.contains("*** DUPLICATE RECEIPT ***"));
        assert!(dup.contains("Bill No: #101"));
    }

    #[test]
    fn test_daily_sales_report() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test_daily.redb");
        let db = Database::open(&db_path).unwrap();

        let items = vec![CartItem {
            code: "101".to_string(),
            name: "Dal Tadka".to_string(),
            price_paise: 13000,
            quantity: 2,
            is_custom: false,
        }];

        let summary = BillSummary::calculate(&items);
        let bill = db
            .save_bill("T1", &items, &summary, PaymentMethod::Cash)
            .unwrap();
        let date_prefix = bill.timestamp.get(..10).unwrap();

        let report = db.get_daily_report(date_prefix).unwrap();
        assert_eq!(report.total_bills, 1);
        assert_eq!(report.total_items_sold, 2);
        assert_eq!(report.subtotal_paise, 26000);
        assert_eq!(report.grand_total_paise, summary.total_paise as u64);
        assert_eq!(report.dine_in_bills, 1);
        assert_eq!(report.parcel_bills, 0);

        let exported = db.export_daily_report(&report).unwrap();
        assert!(exported.contains("DAILY CLOSURE / Z-REPORT"));
        assert!(dir.path().join("daily_report.txt").exists());
    }

    #[test]
    fn test_v2_to_v4_migration_routine() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("v2_db.redb");

        // Seed v2 database
        {
            let legacy_db = redb_legacy::Database::create(&db_path).unwrap();
            let write_txn = legacy_db.begin_write().unwrap();
            {
                const LEGACY_MENU: redb_legacy::TableDefinition<&str, &[u8]> =
                    redb_legacy::TableDefinition::new("menu_items");
                let mut table = write_txn.open_table(LEGACY_MENU).unwrap();
                let item = MenuItem::new("888", "Special Lassi", "Beverages", 5000);
                let serialized = serde_json::to_vec(&item).unwrap();
                table.insert("888", serialized.as_slice()).unwrap();
            }
            write_txn.commit().unwrap();
        }

        // Open with v4 Database
        let db = Database::open(&db_path).unwrap();
        let menu = db.get_menu().unwrap();
        assert!(menu
            .iter()
            .any(|m| m.code == "888" && m.name == "Special Lassi"));
        assert!(dir.path().join("v2_db.redb.v2.bak").exists());
    }

    #[test]
    fn test_unicode_item_exports_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("unicode_export.redb");
        let db = Database::open(&db_path).unwrap();

        let items = vec![CartItem::new_custom(
            "CUSTOM",
            "स्पेशल मटन हांडी तड़का ₹180/kg 🍲🍲",
            25000,
            2,
        )];
        let summary = BillSummary::calculate(&items);
        let bill = db
            .save_bill("T1", &items, &summary, PaymentMethod::Cash)
            .unwrap();

        let dup = db.export_duplicate_receipt(&bill).unwrap();
        assert!(dup.contains("Bill No: #101"));

        let date_prefix = bill.timestamp.get(..10).unwrap();
        let report = db.get_daily_report(date_prefix).unwrap();
        let daily_txt = db.export_daily_report(&report).unwrap();
        assert!(daily_txt.contains("DAILY CLOSURE / Z-REPORT"));
    }

    #[test]
    fn test_missing_next_bill_id_recovers_above_existing_bills() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bill_id_recovery.redb");
        let db = Database::open(&db_path).unwrap();

        let items = vec![CartItem::new_custom("CUSTOM", "Masala Chai", 2000, 1)];
        let summary = BillSummary::calculate(&items);
        let first = db
            .save_bill("T1", &items, &summary, PaymentMethod::Cash)
            .unwrap();
        assert_eq!(first.id, 101);

        // Simulate missing next_bill_id metadata while bill #101 exists
        {
            let write_txn = db.db.begin_write().unwrap();
            {
                let mut meta = write_txn.open_table(META_TABLE).unwrap();
                meta.remove("next_bill_id").unwrap();
            }
            write_txn.commit().unwrap();
        }
        drop(db);

        let reopened = Database::open(&db_path).unwrap();
        let second = reopened
            .save_bill("T2", &items, &summary, PaymentMethod::Upi)
            .unwrap();
        assert_eq!(second.id, 102);

        let bills = reopened.get_recent_bills(10).unwrap();
        assert_eq!(bills.len(), 2);
        assert!(bills.iter().any(|b| b.id == 101));
        assert!(bills.iter().any(|b| b.id == 102));
    }

    #[test]
    fn test_v2_migration_preserves_existing_backup() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("prebak.redb");
        let existing_bak = dir.path().join("prebak.redb.v2.bak");
        fs::write(&existing_bak, b"older-backup-sentinel").unwrap();

        {
            let legacy_db = redb_legacy::Database::create(&db_path).unwrap();
            let write_txn = legacy_db.begin_write().unwrap();
            {
                const LEGACY_MENU: redb_legacy::TableDefinition<&str, &[u8]> =
                    redb_legacy::TableDefinition::new("menu_items");
                let mut table = write_txn.open_table(LEGACY_MENU).unwrap();
                let item = MenuItem::new("777", "Kheer", "Sides", 7000);
                table
                    .insert("777", serde_json::to_vec(&item).unwrap().as_slice())
                    .unwrap();
            }
            write_txn.commit().unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        assert_eq!(fs::read(&existing_bak).unwrap(), b"older-backup-sentinel");
        assert!(db.get_menu().unwrap().iter().any(|m| m.code == "777"));

        let suffixed_backups: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("prebak.redb.v2.bak."))
            })
            .collect();
        assert_eq!(suffixed_backups.len(), 1);
        assert!(fs::metadata(&suffixed_backups[0]).unwrap().len() > 0);
    }

    #[test]
    fn test_load_active_tables_skips_corrupted_row() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("corrupt_active.redb");
        let db = Database::open(&db_path).unwrap();

        let mut valid_order = TableOrder::new("T2", "Table 2");
        valid_order.status = TableStatus::Ordering;
        valid_order
            .items
            .push(CartItem::new_custom("CUSTOM", "Chai", 2000, 1));
        db.save_active_table(&valid_order).unwrap();

        {
            let write_txn = db.db.begin_write().unwrap();
            {
                let mut table = write_txn.open_table(ACTIVE_TABLES_TABLE).unwrap();
                table.insert("T1", b"{not-valid-json".as_slice()).unwrap();
            }
            write_txn.commit().unwrap();
        }

        let loaded = db.load_active_tables().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "T2");
        assert_eq!(loaded[0].items.len(), 1);
    }

    #[test]
    fn test_save_bill_clears_active_table_custom_id() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("clear_custom_active.redb");
        let db = Database::open(&db_path).unwrap();

        let mut custom_table = TableOrder::new("Garden 1", "Garden 1");
        custom_table.status = TableStatus::Ordering;
        custom_table
            .items
            .push(CartItem::new_custom("CUSTOM", "Lassi", 6000, 1));
        db.save_active_table(&custom_table).unwrap();
        assert_eq!(db.load_active_tables().unwrap().len(), 1);

        let summary = BillSummary::calculate(&custom_table.items);
        db.save_bill(
            "Garden 1",
            &custom_table.items,
            &summary,
            PaymentMethod::Cash,
        )
        .unwrap();
        assert!(db.load_active_tables().unwrap().is_empty());
    }
}
