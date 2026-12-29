// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use aidash_server::database::classification::{Classification::WorkspaceOwned, Table, table};

// GCIP uses the shared identity and browser exchange tables.
pub const TABLES: &[Table] = &[table("billing", "workspace_billing", WorkspaceOwned)];
