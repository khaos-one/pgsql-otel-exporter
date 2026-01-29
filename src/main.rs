use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use opentelemetry::metrics::{Gauge, MeterProvider};
use opentelemetry::KeyValue;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::Resource;
use tokio_postgres::NoTls;
use tonic::metadata::MetadataMap;
use tracing::{error, info, warn};

#[derive(Clone, Debug)]
struct Config {
    pg_base_url: String,
    pg_user: String,
    pg_password: String,
    pg_connect_db: String,
    interval_seconds: u64,
    table_limit: Option<i64>,
    otlp_endpoint: String,
    service_name: String,
    otel_auth_user: Option<String>,
    otel_auth_password: Option<String>,
    otlp_use_http: bool,
}

impl Config {
    fn from_env() -> Result<Self> {
        let pg_base_url = std::env::var("PG_BASE_URL").unwrap_or_else(|_| "host=127.0.0.1 port=5432".to_string());
        let pg_user = std::env::var("PG_USER").unwrap_or_else(|_| "postgres".to_string());
        let pg_password = std::env::var("PG_PASSWORD").unwrap_or_else(|_| "".to_string());
        let pg_connect_db = std::env::var("PG_CONNECT_DB").unwrap_or_else(|_| "postgres".to_string());

        let interval_seconds = std::env::var("SCRAPE_INTERVAL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(60);

        let table_limit = match std::env::var("PG_TABLE_LIMIT").ok().and_then(|v| v.parse::<i64>().ok()) {
            None => Some(500),
            Some(0) | Some(-1) => None,
            Some(n) if n > 0 => Some(n),
            _ => Some(500),
        };

        let otlp_endpoint =
            std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:4317".to_string());

        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .or_else(|_| std::env::var("SERVICE_NAME"))
            .unwrap_or_else(|_| "pgsql-otel-exporter".to_string());

        let otel_auth_user = std::env::var("OTEL_AUTH_USER")
            .or_else(|_| std::env::var("OPENOBSERVE_USER"))
            .ok()
            .filter(|s| !s.is_empty());
        let otel_auth_password = std::env::var("OTEL_AUTH_PASSWORD")
            .or_else(|_| std::env::var("OPENOBSERVE_API_KEY"))
            .ok()
            .filter(|s| !s.is_empty());

        let otlp_use_http = std::env::var("OTEL_USE_HTTP")
            .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL").map(|v| if v.eq_ignore_ascii_case("http") { "true".to_string() } else { "false".to_string() }))
            .ok()
            .and_then(|v| v.parse::<bool>().ok())
            .unwrap_or(false);

        Ok(Self {
            pg_base_url,
            pg_user,
            pg_password,
            pg_connect_db,
            interval_seconds,
            table_limit,
            otlp_endpoint,
            service_name,
            otel_auth_user,
            otel_auth_password,
            otlp_use_http,
        })
    }

    fn pg_conn_str_for_db(&self, dbname: &str) -> String {
        if self.pg_password.is_empty() {
            format!(
                "{} user={} dbname={}",
                self.pg_base_url, self.pg_user, dbname
            )
        } else {
            format!(
                "{} user={} password={} dbname={}",
                self.pg_base_url, self.pg_user, self.pg_password, dbname
            )
        }
    }
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn build_otel_auth_basic_value(cfg: &Config) -> Option<String> {
    let user = cfg.otel_auth_user.as_deref()?;
    let password = cfg.otel_auth_password.as_deref()?;
    let credentials = format!("{}:{}", user, password);
    let encoded = base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes());
    Some(format!("Basic {}", encoded))
}

fn build_otel_auth_metadata(cfg: &Config) -> Option<MetadataMap> {
    let value = build_otel_auth_basic_value(cfg)?;
    let mut map = MetadataMap::new();
    if let Ok(v) = value.parse() {
        map.insert("authorization", v);
        Some(map)
    } else {
        None
    }
}

fn build_otel_auth_headers_http(cfg: &Config) -> Option<std::collections::HashMap<String, String>> {
    let value = build_otel_auth_basic_value(cfg)?;
    let mut map = std::collections::HashMap::new();
    map.insert("Authorization".to_string(), value);
    Some(map)
}

fn init_meter_provider(cfg: &Config) -> Result<SdkMeterProvider> {
    use opentelemetry_otlp::MetricsExporterBuilder;

    let exporter_builder: MetricsExporterBuilder = if cfg.otlp_use_http {
        let mut b = opentelemetry_otlp::new_exporter()
            .http()
            .with_endpoint(cfg.otlp_endpoint.clone());
        if let Some(h) = build_otel_auth_headers_http(cfg) {
            b = b.with_headers(h);
        }
        b.into()
    } else {
        let mut b = opentelemetry_otlp::new_exporter()
            .tonic()
            .with_endpoint(cfg.otlp_endpoint.clone());
        if let Some(metadata) = build_otel_auth_metadata(cfg) {
            b = b.with_metadata(metadata);
        }
        b.into()
    };

    let resource = Resource::new(vec![KeyValue::new("service.name", cfg.service_name.clone())]);

    let provider = opentelemetry_otlp::new_pipeline()
        .metrics(opentelemetry_sdk::runtime::Tokio)
        .with_exporter(exporter_builder)
        .with_resource(resource)
        .with_period(Duration::from_secs(10))
        .with_timeout(Duration::from_secs(10))
        .build()
        .context("failed to build otlp metrics pipeline")?;

    Ok(provider)
}

#[derive(Debug)]
struct Metrics {
    db_size_mb: Gauge<f64>,
    table_size_mb: Gauge<f64>,
}

impl Metrics {
    fn new(meter_provider: &SdkMeterProvider) -> Result<Self> {
        let meter = meter_provider.meter("pgsql-otel-exporter");
        let db_size_mb = meter
            .f64_gauge("pgsql.database.size_mb")
            .with_description("Размер базы данных в мегабайтах (MB)")
            .with_unit("MB")
            .init();

        let table_size_mb = meter
            .f64_gauge("pgsql.table.size_mb")
            .with_description("Размер таблицы (pg_total_relation_size) в мегабайтах (MB)")
            .with_unit("MB")
            .init();

        Ok(Self {
            db_size_mb,
            table_size_mb,
        })
    }
}

#[derive(Debug)]
struct DbSizeRow {
    datname: String,
    bytes: i64,
}

#[derive(Debug)]
struct TableSizeRow {
    schema: String,
    table: String,
    bytes: i64,
}

fn bytes_to_mb(bytes: i64) -> f64 {
    (bytes as f64) / 1_000_000.0
}

async fn fetch_database_sizes(cfg: &Config) -> Result<Vec<DbSizeRow>> {
    let conn_str = cfg.pg_conn_str_for_db(&cfg.pg_connect_db);
    let (client, connection) = tokio_postgres::connect(&conn_str, NoTls)
        .await
        .context("PG connect (base) failed")?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            error!(error = %e, "pg connection error");
        }
    });

    let rows = client
        .query(
            r#"
            SELECT datname, pg_database_size(datname) AS bytes
            FROM pg_database
            WHERE datallowconn AND NOT datistemplate
            ORDER BY bytes DESC
            "#,
            &[],
        )
        .await
        .context("query database sizes failed")?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(DbSizeRow {
            datname: r.get::<_, String>(0),
            bytes: r.get::<_, i64>(1),
        });
    }
    Ok(out)
}

async fn fetch_table_sizes_for_db(cfg: &Config, dbname: &str) -> Result<Vec<TableSizeRow>> {
    let conn_str = cfg.pg_conn_str_for_db(dbname);
    let (client, connection) = tokio_postgres::connect(&conn_str, NoTls)
        .await
        .with_context(|| format!("PG connect failed for db={}", dbname))?;
    tokio::spawn(async move {
        if let Err(e) = connection.await {
            error!(error = %e, "pg connection error");
        }
    });

    let base_sql = r#"
        SELECT
            n.nspname AS schema,
            c.relname AS table,
            pg_total_relation_size(c.oid) AS bytes
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind = 'r'
          AND n.nspname NOT IN ('pg_catalog', 'information_schema')
          AND n.nspname NOT LIKE 'pg_toast%'
        ORDER BY bytes DESC
    "#;

    let sql = if cfg.table_limit.is_some() {
        format!("{}\nLIMIT $1", base_sql)
    } else {
        base_sql.to_string()
    };

    let rows = if let Some(limit) = cfg.table_limit {
        client
            .query(&sql, &[&limit])
            .await
            .with_context(|| format!("query table sizes failed for db={}", dbname))?
    } else {
        client
            .query(&sql, &[])
            .await
            .with_context(|| format!("query table sizes failed for db={}", dbname))?
    };

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(TableSizeRow {
            schema: r.get::<_, String>(0),
            table: r.get::<_, String>(1),
            bytes: r.get::<_, i64>(2),
        });
    }
    Ok(out)
}

async fn scrape_once(cfg: &Config, metrics: &Metrics) -> Result<()> {
    let db_sizes = fetch_database_sizes(cfg).await?;

    let mut dbnames = Vec::with_capacity(db_sizes.len());
    for db in &db_sizes {
        dbnames.push(db.datname.clone());
    }

    for db in db_sizes {
        let mb = bytes_to_mb(db.bytes);
        metrics.db_size_mb.record(mb, &[KeyValue::new("db.name", db.datname)]);
    }

    let mut tasks = Vec::with_capacity(dbnames.len());
    for dbname in dbnames {
        let cfg = cfg.clone();
        tasks.push(tokio::spawn(async move {
            let res = fetch_table_sizes_for_db(&cfg, &dbname).await;
            (dbname, res)
        }));
    }

    let mut per_db: HashMap<String, Vec<TableSizeRow>> = HashMap::new();
    for t in tasks {
        match t.await {
            Ok((dbname, Ok(rows))) => {
                per_db.insert(dbname, rows);
            }
            Ok((dbname, Err(e))) => {
                warn!(db = %dbname, error = %e, "failed to fetch table sizes");
            }
            Err(e) => {
                warn!(error = %e, "join error while fetching table sizes");
            }
        }
    }

    for (dbname, rows) in per_db {
        for r in rows {
            let mb = bytes_to_mb(r.bytes);
            metrics.table_size_mb.record(
                mb,
                &[
                    KeyValue::new("db.name", dbname.clone()),
                    KeyValue::new("db.schema", r.schema),
                    KeyValue::new("db.table", r.table),
                ],
            );
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();

    let cfg = Config::from_env()?;
    info!(
        interval_seconds = cfg.interval_seconds,
        otlp_endpoint = %cfg.otlp_endpoint,
        pg_connect_db = %cfg.pg_connect_db,
        table_limit = ?cfg.table_limit,
        "starting exporter"
    );

    let meter_provider = init_meter_provider(&cfg)?;
    let metrics = Metrics::new(&meter_provider)?;

    let mut ticker = tokio::time::interval(Duration::from_secs(cfg.interval_seconds));

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(e) = scrape_once(&cfg, &metrics).await {
                    error!(error = %e, "scrape failed");
                } else {
                    info!("scrape completed");
                }
            }
            _ = tokio::signal::ctrl_c() => {
                info!("shutdown signal received");
                break;
            }
        }
    }

    meter_provider.shutdown().context("meter provider shutdown failed")?;
    Ok(())
}
