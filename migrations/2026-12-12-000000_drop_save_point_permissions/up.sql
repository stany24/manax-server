-- ReadSavePoints and WriteSavePoints are retired: save points are the owner's alone.
DELETE FROM user_permissions WHERE permission IN (81, 82);
