//! The stored permissions of the users, and those a new user gets from their role.

use std::collections::BTreeSet;

use diesel::prelude::*;
use manax_library::dto::permission::Permission;
use manax_library::dto::user::UserRole;

use crate::schema::user_permissions;

/// What a new user of the role gets, as the C# `GetDefaultPermissionsForRole`: each role has those of the one below.
pub fn defaults(role: UserRole) -> Vec<Permission> {
    use Permission::*;
    let mut permissions = vec![
        ReadSeries,
        ReadChapters,
        ReadSelfStats,
        ReadLibraries,
        ReadRanks,
        ReadTags,
        ReadFeatures,
        ReadPersons,
        ReadAgeRatings,
        ReadVolumes,
        ReadChapterRead,
        ReadMyCategories,
        WriteIssues,
        SetMyRank,
        WriteChapterRead,
        WriteMyCategories,
    ];
    if role >= UserRole::Admin {
        permissions.extend([
            ReadAllIssues,
            ReadUsers,
            ReadServerStats,
            WriteSeries,
            UploadChapter,
            WriteRanks,
            WritePersonRoles,
            WriteVolumes,
            DeletePersonRoles,
            DeleteIssues,
            DeleteRanks,
            DeleteVolumes,
        ]);
    }
    if role >= UserRole::Owner {
        permissions.extend([
            ReadPermissions,
            WritePermissions,
            ReadSavePoints,
            ReadServerSettings,
            WriteUsers,
            WriteServerSettings,
            WriteSavePoints,
            WriteLibraries,
            WriteTags,
            WriteFeatures,
            WritePersons,
            DeleteTags,
            DeleteSeries,
            DeleteChapters,
            DeleteLibraries,
            DeleteUsers,
            ResetPasswords,
            DeletePersons,
            WriteAgeRatings,
            DeleteAgeRatings,
        ]);
    }
    permissions
}

/// The permissions of the user, by number. Stored numbers that are no permission are left out.
pub fn of(connection: &mut SqliteConnection, user_id: i64) -> QueryResult<Vec<Permission>> {
    let codes: Vec<i32> = user_permissions::table
        .filter(user_permissions::user_id.eq(user_id))
        .order(user_permissions::permission)
        .select(user_permissions::permission)
        .load(connection)?;
    Ok(codes.into_iter().filter_map(Permission::from_code).collect())
}

/// Replaces the permissions of the user.
pub fn set(connection: &mut SqliteConnection, user_id: i64, permissions: &[Permission]) -> QueryResult<()> {
    let rows: Vec<_> = permissions
        .iter()
        .map(|permission| *permission as i32)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|code| {
            (
                user_permissions::user_id.eq(user_id),
                user_permissions::permission.eq(code),
            )
        })
        .collect();
    connection.transaction(|connection| {
        diesel::delete(user_permissions::table.filter(user_permissions::user_id.eq(user_id))).execute(connection)?;
        diesel::insert_into(user_permissions::table)
            .values(&rows)
            .execute(connection)?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_gets_every_permission_and_each_role_those_below() {
        let owner: BTreeSet<_> = defaults(UserRole::Owner).into_iter().collect();
        assert_eq!(owner, Permission::ALL.iter().copied().collect());
        let admin: BTreeSet<_> = defaults(UserRole::Admin).into_iter().collect();
        let user: BTreeSet<_> = defaults(UserRole::User).into_iter().collect();
        assert!(user.is_subset(&admin) && admin.is_subset(&owner));
        assert_eq!((user.len(), admin.len(), owner.len()), (16, 28, 48));
    }
}
