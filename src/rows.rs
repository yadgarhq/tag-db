//! One row, one `Tag`.

use sqlx::mysql::MySqlRow;
use sqlx::Row;
use tonic::Status;

use crate::pb::yadgar::common::v1::Meta;
use crate::pb::yadgar::tag::v1::Tag;
use crate::status::internal;

/// Named once, so the three read paths cannot drift into selecting different
/// columns and [`row_to_tag`] cannot ask for one a statement forgot.
///
/// The timestamps are selected as epoch seconds: this crate builds sqlx
/// without a date-time feature, and `Meta` carries seconds.
pub const COLUMNS: &str = "id, version, project_id, owner_user_id, team_id, visibility, \
     created_by, updated_by, \
     CAST(UNIX_TIMESTAMP(created_at) AS SIGNED) AS created_s, \
     CAST(UNIX_TIMESTAMP(updated_at) AS SIGNED) AS updated_s, \
     name, status, canonical_urn, usage_count, is_prefix, is_reserved";

fn seconds(row: &MySqlRow, column: &str) -> Result<prost_types::Timestamp, Status> {
    Ok(prost_types::Timestamp {
        seconds: row.try_get(column).map_err(internal)?,
        nanos: 0,
    })
}

pub fn row_to_tag(row: &MySqlRow) -> Result<Tag, Status> {
    let get = |name| row.try_get::<String, _>(name).map_err(internal);
    Ok(Tag {
        meta: Some(Meta {
            id: get("id")?,
            version: row.try_get("version").map_err(internal)?,
            project_id: get("project_id")?,
            owner_user_id: get("owner_user_id")?,
            team_id: get("team_id")?,
            visibility: i32::from(row.try_get::<i8, _>("visibility").map_err(internal)?),
            created_by: get("created_by")?,
            updated_by: get("updated_by")?,
            created_at: Some(seconds(row, "created_s")?),
            updated_at: Some(seconds(row, "updated_s")?),
            ..Default::default()
        }),
        name: get("name")?,
        status: i32::from(row.try_get::<i8, _>("status").map_err(internal)?),
        canonical_urn: row
            .try_get::<Option<String>, _>("canonical_urn")
            .map_err(internal)?
            .unwrap_or_default(),
        usage_count: row.try_get("usage_count").map_err(internal)?,
        is_prefix: row.try_get("is_prefix").map_err(internal)?,
        is_reserved: row.try_get("is_reserved").map_err(internal)?,
    })
}
