use std::sync::{Arc, RwLock};

use rusqlite::{OptionalExtension, params};

use crate::config::{ModelConfig, parse_effort};
use crate::storage::{Database, Result};

#[derive(Clone, Copy)]
pub(crate) enum Preference {
    Model,
    Reasoning,
}

impl Preference {
    fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Reasoning => "reasoning_effort",
        }
    }

    pub(crate) fn value(self, model: &ModelConfig) -> &str {
        match self {
            Self::Model => &model.model,
            Self::Reasoning => model.effort(),
        }
    }

    fn set(self, model: &mut ModelConfig, value: &str) -> Result<()> {
        match self {
            Self::Model => model.select_model(value)?,
            Self::Reasoning => model.reasoning_effort = parse_effort(value)?,
        }
        Ok(())
    }
}

pub(crate) struct Models {
    base: ModelConfig,
    endpoint_id: i64,
    current: RwLock<Arc<ModelConfig>>,
}

impl Models {
    pub(crate) fn load(db: &Database, base: &ModelConfig) -> Result<Arc<Self>> {
        let base = base.clone();
        let endpoint_id = crate::fnv64(base.endpoint().as_bytes()) as i64;
        db.blocking(move |db| {
            let tx = db.transaction()?;
            let mut current = base.clone();
            for field in [Preference::Model, Preference::Reasoning] {
                tx.execute(
                    "DELETE FROM model_preferences WHERE name=? AND (endpoint_id<>? OR configured<>?)",
                    params![field.name(), endpoint_id, field.value(&base)],
                )?;
                let value: Option<String> = tx.query_row(
                    "SELECT value FROM model_preferences WHERE name=?", [field.name()], |r| r.get(0),
                ).optional()?;
                if let Some(value) = value {
                    field.set(&mut current, &value)?;
                }
            }
            tx.commit()?;
            Ok(Arc::new(Self { base, endpoint_id, current: RwLock::new(Arc::new(current)) }))
        })
    }

    pub(crate) fn snapshot(&self) -> Arc<ModelConfig> {
        self.current.read().unwrap().clone()
    }

    pub(crate) async fn change(
        self: &Arc<Self>,
        db: &Database,
        field: Preference,
        value: String,
    ) -> Result<Arc<ModelConfig>> {
        let models = self.clone();
        db.write(move |db| {
            let previous = models.snapshot();
            let configured = field.value(&models.base);
            let mut next = (*previous).clone();
            let value = if value.eq_ignore_ascii_case("reset") { configured } else { value.as_str() };
            field.set(&mut next, value)?;
            let selected = field.value(&next);
            if selected == field.value(&previous) {
                return Ok(previous);
            }
            if selected == configured {
                db.execute("DELETE FROM model_preferences WHERE name=?", [field.name()])?;
            } else {
                db.execute(
                    "INSERT INTO model_preferences(name,endpoint_id,configured,value) VALUES(?,?,?,?)
                     ON CONFLICT(name) DO UPDATE SET value=excluded.value",
                    params![field.name(), models.endpoint_id, configured, selected],
                )?;
            }
            let next = Arc::new(next);
            *models.current.write().unwrap() = next.clone();
            Ok(next)
        }).await
    }
}
