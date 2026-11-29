use crate::error::{DbEngineError, Result};
use mongodb::Client;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

pub struct ConnectionInfo {
    #[allow(dead_code)]
    pub id: u64,
    #[allow(dead_code)]
    pub uri: String,
    #[allow(dead_code)]
    pub name: String,
    pub client: Arc<Client>,
}

pub struct ConnectionManager {
    connections: HashMap<u64, Arc<RwLock<ConnectionInfo>>>,
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self {
            connections: HashMap::new(),
        }
    }

    /// Insert an already-verified client with a caller-supplied ID.
    /// Used by `dbengine_connect` which manages the global ID counter.
    pub fn insert_client_with_id(
        &mut self,
        id: u64,
        uri: String,
        name: String,
        client: Arc<Client>,
    ) {
        let info = Arc::new(RwLock::new(ConnectionInfo {
            id,
            uri,
            name,
            client,
        }));
        self.connections.insert(id, info);
        info!(conn_id = id, "Client inserted into manager");
    }

    /// Remove a client from the manager. Sync operation.
    pub fn remove_client(&mut self, conn_id: u64) -> Result<()> {
        self.connections.remove(&conn_id).ok_or_else(|| {
            DbEngineError::Connection(format!("Connection {} not found", conn_id))
        })?;
        info!(conn_id = conn_id, "Client removed from manager");
        Ok(())
    }

    pub fn get_client(&self, conn_id: u64) -> Result<Arc<Client>> {
        let info = self.connections.get(&conn_id).ok_or_else(|| {
            DbEngineError::Connection(format!("Connection {} not found", conn_id))
        })?;

        let client = info
            .try_read()
            .map_err(|e| DbEngineError::EngineLock(e.to_string()))?
            .client
            .clone();

        Ok(client)
    }
}
