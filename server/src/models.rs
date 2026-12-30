//! Transaction-bound records. The migrations own constraints, indexes and policies.
use crate::Result;
use reinhardt::db::orm::{AtomicTransaction, Model};
use uuid::Uuid;

macro_rules! write_row {
    ($row:ident, $($key:ident: $accessor:ident),+) => {
        impl $row {
            pub async fn add(&self, tx:&mut AtomicTransaction) -> Result<()> {
                Self::objects().insert_with_executor(tx,self).await?;
                Ok(())
            }
            pub async fn put(&self, tx:&mut AtomicTransaction) -> Result<()> {
                Self::objects().save_with_executor(tx,self).await?;
                Ok(())
            }
            pub async fn remove(&self, tx:&mut AtomicTransaction) -> Result<()> {
                Self::objects()$(.filter(Self::$accessor().eq(self.$key.clone())))+
                    .delete_with_conn(tx).await?;
                Ok(())
            }
        }
    }
}
macro_rules! tenant_rows {
	($row:ident, $scope:ident) => {
		impl $row {
			pub async fn rows(tx: &mut AtomicTransaction, tenant: Uuid) -> Result<Vec<Self>> {
				Ok(Self::objects()
					.filter(Self::$scope().eq(tenant))
					.all_with_executor(tx)
					.await?)
			}
		}
	};
}
macro_rules! workspace_rows {
	($row:ident, $scope:ident) => {
		impl $row {
			pub async fn rows(tx: &mut AtomicTransaction, workspace: Uuid) -> Result<Vec<Self>> {
				Ok(Self::objects()
					.filter(Self::$scope().eq(workspace))
					.all_with_executor(tx)
					.await?)
			}
		}
	};
}
mod workspaces;
pub use workspaces::*;
mod identity;
pub use identity::*;
mod registry;
pub use registry::*;
mod execution;
pub use execution::*;
mod knowledge;
pub use knowledge::*;
