// The tables of migrations/, as `diesel print-schema` writes them (INTEGER ids declared BigInt, for i64).

diesel::table! {
    backup_changes (id) {
        id -> BigInt,
        save_point_id -> BigInt,
        path -> Text,
    }
}

diesel::table! {
    age_ratings (id) {
        id -> BigInt,
        name -> Text,
        value -> BigInt,
    }
}

diesel::table! {
    save_points (id) {
        id -> BigInt,
        path -> Text,
        creation -> TimestamptzSqlite,
    }
}

diesel::table! {
    history (chapter_id, user_id) {
        chapter_id -> BigInt,
        user_id -> BigInt,
        date -> TimestamptzSqlite,
        seconds -> BigInt,
        listed -> Bool,
    }
}

diesel::table! {
    libraries (id) {
        id -> BigInt,
        name -> Text,
        creation -> TimestamptzSqlite,
        age_rating_id -> Nullable<BigInt>,
    }
}

diesel::table! {
    users (id) {
        id -> BigInt,
        username -> Text,
        password_hash -> Text,
        role -> Integer,
        creation -> TimestamptzSqlite,
        last_login -> Nullable<TimestamptzSqlite>,
        age_rating_id -> BigInt,
    }
}

diesel::table! {
    user_permissions (user_id, permission) {
        user_id -> BigInt,
        permission -> Integer,
    }
}

diesel::table! {
    sessions (id) {
        id -> BigInt,
        user_id -> BigInt,
        token_hash -> Text,
        previous_token_hash -> Nullable<Text>,
        created -> TimestamptzSqlite,
        expiry -> TimestamptzSqlite,
        kind -> Integer,
    }
}

diesel::table! {
    login_attempts (id) {
        id -> BigInt,
        username -> Text,
        origin -> Text,
        timestamp -> TimestamptzSqlite,
        success -> Bool,
        kind -> Text,
    }
}

diesel::table! {
    series (id) {
        id -> BigInt,
        save_point_id -> BigInt,
        library_id -> Nullable<BigInt>,
        age_rating_id -> Nullable<BigInt>,
        is_age_rating_manual -> Bool,
        title -> Text,
        description -> Text,
        status -> Integer,
        creation -> TimestamptzSqlite,
        last_modification -> TimestamptzSqlite,
        poster_width -> Nullable<BigInt>,
    }
}

diesel::table! {
    chapters (id) {
        id -> BigInt,
        serie_id -> BigInt,
        uploader_id -> Nullable<BigInt>,
        number -> BigInt,
        title -> Nullable<Text>,
        number_of_pages -> BigInt,
        min_page_width -> BigInt,
        creation -> TimestamptzSqlite,
        last_modification -> TimestamptzSqlite,
    }
}

diesel::table! {
    alternative_titles (id) {
        id -> BigInt,
        serie_id -> BigInt,
        name -> Text,
        language -> Text,
    }
}

diesel::table! {
    serie_relations (serie_id, related_serie_id) {
        serie_id -> BigInt,
        related_serie_id -> BigInt,
        relation_type -> Integer,
    }
}

diesel::table! {
    serie_links (directory) {
        directory -> Text,
        serie_id -> BigInt,
    }
}

diesel::table! {
    similar_series (serie_id, similar_serie_id) {
        serie_id -> BigInt,
        similar_serie_id -> BigInt,
    }
}

diesel::table! {
    reads (chapter_id, user_id) {
        chapter_id -> BigInt,
        user_id -> BigInt,
        page -> BigInt,
        date -> TimestamptzSqlite,
    }
}

diesel::table! {
    tags (id) {
        id -> BigInt,
        name -> Text,
        color_argb -> Integer,
        age_rating_id -> Nullable<BigInt>,
    }
}

diesel::table! {
    serie_tags (serie_id, tag_id) {
        serie_id -> BigInt,
        tag_id -> BigInt,
    }
}

diesel::table! {
    persons (id) {
        id -> BigInt,
        first_name -> Text,
        last_name -> Text,
        pseudonym -> Text,
        description -> Text,
    }
}

diesel::table! {
    person_roles (id) {
        id -> BigInt,
        name -> Text,
    }
}

diesel::table! {
    serie_persons (serie_id, person_id, person_role_id) {
        serie_id -> BigInt,
        person_id -> BigInt,
        person_role_id -> BigInt,
    }
}

diesel::table! {
    volumes (id) {
        id -> BigInt,
        serie_id -> BigInt,
        start_index -> BigInt,
        end_index -> BigInt,
        title -> Text,
    }
}

diesel::table! {
    ranks (id) {
        id -> BigInt,
        value -> BigInt,
        name -> Text,
    }
}

diesel::table! {
    user_ranks (user_id, serie_id) {
        user_id -> BigInt,
        serie_id -> BigInt,
        rank_id -> BigInt,
    }
}

diesel::table! {
    user_categories (id) {
        id -> BigInt,
        user_id -> BigInt,
        name -> Text,
        order -> Integer,
    }
}

diesel::table! {
    user_category_series (user_category_id, serie_id) {
        user_category_id -> BigInt,
        serie_id -> BigInt,
        added -> TimestamptzSqlite,
    }
}

diesel::table! {
    source_plugins (id) {
        id -> BigInt,
        key -> Text,
        definition -> Text,
    }
}

diesel::table! {
    serie_sources (source_plugin_id, serie_id) {
        source_plugin_id -> BigInt,
        serie_id -> BigInt,
        external_id -> Text,
    }
}

diesel::table! {
    special_chapters (id) {
        id -> BigInt,
        serie_id -> BigInt,
        uploader_id -> Nullable<BigInt>,
        after_number -> Nullable<BigInt>,
        position -> BigInt,
        title -> Text,
        number_of_pages -> BigInt,
        min_page_width -> BigInt,
        creation -> TimestamptzSqlite,
        last_modification -> TimestamptzSqlite,
    }
}

diesel::table! {
    special_reads (chapter_id, user_id) {
        chapter_id -> BigInt,
        user_id -> BigInt,
        page -> BigInt,
        date -> TimestamptzSqlite,
    }
}

diesel::table! {
    special_history (chapter_id, user_id) {
        chapter_id -> BigInt,
        user_id -> BigInt,
        date -> TimestamptzSqlite,
        seconds -> BigInt,
        listed -> Bool,
    }
}

// Views over the chapters of both kinds: only read. `special` is compared with whether they are wanted
// (`every_chapter::special.le(specials)`).
diesel::table! {
    every_chapter (id) {
        id -> BigInt,
        serie_id -> BigInt,
        place -> Nullable<BigInt>,
        position -> Nullable<BigInt>,
        title -> Nullable<Text>,
        number_of_pages -> BigInt,
        creation -> TimestamptzSqlite,
        last_modification -> TimestamptzSqlite,
        special -> Bool,
    }
}

diesel::table! {
    every_read (chapter_id, user_id) {
        chapter_id -> BigInt,
        user_id -> BigInt,
        page -> BigInt,
        date -> TimestamptzSqlite,
        serie_id -> BigInt,
        place -> Nullable<BigInt>,
        position -> Nullable<BigInt>,
        number_of_pages -> BigInt,
        special -> Bool,
    }
}

diesel::table! {
    every_history (chapter_id, user_id) {
        chapter_id -> BigInt,
        user_id -> BigInt,
        date -> TimestamptzSqlite,
        seconds -> BigInt,
        listed -> Bool,
        serie_id -> BigInt,
        place -> Nullable<BigInt>,
        position -> Nullable<BigInt>,
        special -> Bool,
    }
}

diesel::joinable!(serie_sources -> source_plugins (source_plugin_id));
diesel::joinable!(serie_sources -> series (serie_id));
diesel::joinable!(user_categories -> users (user_id));
diesel::joinable!(user_category_series -> user_categories (user_category_id));
diesel::joinable!(user_category_series -> series (serie_id));
diesel::joinable!(user_ranks -> ranks (rank_id));
diesel::joinable!(user_ranks -> series (serie_id));
diesel::joinable!(user_ranks -> users (user_id));
diesel::joinable!(alternative_titles -> series (serie_id));
diesel::joinable!(reads -> chapters (chapter_id));
diesel::joinable!(reads -> users (user_id));
diesel::joinable!(history -> chapters (chapter_id));
diesel::joinable!(history -> users (user_id));
diesel::table! {
    automatic_chapter_issues (chapter_id, problem) {
        chapter_id -> BigInt,
        problem -> Integer,
        created_at -> TimestamptzSqlite,
    }
}

diesel::table! {
    automatic_serie_issues (serie_id, problem) {
        serie_id -> BigInt,
        problem -> Integer,
        created_at -> TimestamptzSqlite,
    }
}

diesel::table! {
    reported_chapter_issue_types (id) {
        id -> BigInt,
        name -> Text,
    }
}

diesel::table! {
    reported_serie_issue_types (id) {
        id -> BigInt,
        name -> Text,
    }
}

diesel::table! {
    reported_chapter_issues (id) {
        id -> BigInt,
        created_at -> TimestamptzSqlite,
        user_id -> Nullable<BigInt>,
        chapter_id -> BigInt,
        problem_id -> BigInt,
    }
}

diesel::table! {
    reported_serie_issues (id) {
        id -> BigInt,
        created_at -> TimestamptzSqlite,
        user_id -> Nullable<BigInt>,
        serie_id -> BigInt,
        problem_id -> BigInt,
    }
}

diesel::joinable!(automatic_chapter_issues -> chapters (chapter_id));
diesel::joinable!(automatic_serie_issues -> series (serie_id));
diesel::joinable!(reported_chapter_issues -> chapters (chapter_id));
diesel::joinable!(reported_chapter_issues -> reported_chapter_issue_types (problem_id));
diesel::joinable!(reported_chapter_issues -> users (user_id));
diesel::joinable!(reported_serie_issues -> reported_serie_issue_types (problem_id));
diesel::joinable!(reported_serie_issues -> series (serie_id));
diesel::joinable!(reported_serie_issues -> users (user_id));
diesel::joinable!(chapters -> series (serie_id));
diesel::joinable!(chapters -> users (uploader_id));
diesel::joinable!(libraries -> age_ratings (age_rating_id));
diesel::joinable!(series -> age_ratings (age_rating_id));
diesel::joinable!(series -> libraries (library_id));
diesel::joinable!(series -> save_points (save_point_id));
diesel::joinable!(serie_links -> series (serie_id));
diesel::joinable!(serie_persons -> person_roles (person_role_id));
diesel::joinable!(serie_persons -> persons (person_id));
diesel::joinable!(serie_persons -> series (serie_id));
diesel::joinable!(serie_tags -> series (serie_id));
diesel::joinable!(serie_tags -> tags (tag_id));
diesel::joinable!(sessions -> users (user_id));
diesel::joinable!(tags -> age_ratings (age_rating_id));
diesel::joinable!(user_permissions -> users (user_id));
diesel::joinable!(users -> age_ratings (age_rating_id));
diesel::joinable!(volumes -> series (serie_id));

diesel::allow_tables_to_appear_in_same_query!(
    history,
    age_ratings,
    alternative_titles,
    automatic_chapter_issues,
    automatic_serie_issues,
    chapters,
    every_chapter,
    every_history,
    every_read,
    libraries,
    login_attempts,
    person_roles,
    persons,
    ranks,
    reads,
    reported_chapter_issue_types,
    reported_chapter_issues,
    reported_serie_issue_types,
    reported_serie_issues,
    save_points,
    serie_links,
    serie_persons,
    serie_relations,
    serie_sources,
    serie_tags,
    series,
    sessions,
    similar_series,
    source_plugins,
    special_chapters,
    special_history,
    special_reads,
    tags,
    user_permissions,
    user_categories,
    user_category_series,
    user_ranks,
    users,
    volumes,
);
