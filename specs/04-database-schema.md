# 04. Database Schema

| | |
|---|---|
| Status | Design complete, not implemented |
| Engine | PostgreSQL 18 (see `docs/tech-stack.md` section 7) |
| Access | Only the Rust API talks to the database, through `sqlx` |
| Related | [03-domain-model.md](03-domain-model.md) for lifecycles, [05-reference-data.md](05-reference-data.md) for seed values |

This document is the single source of truth for table names, column names and allowed values. Every other document uses these names exactly. If a name must change, change it here first.

## 1. Conventions

| Topic | Rule |
|---|---|
| Naming | `snake_case`. Table names are plural. Foreign keys end in `_id` (uuid or integer key) or `_code` (text key). |
| Primary keys | `id uuid`, a UUIDv7 generated in Rust with `Uuid::now_v7()`. The column also has `DEFAULT uuidv7()` so seeds and tests can omit it. |
| Lookup keys | Small lookup tables (religions, sects, castes, languages and so on) use a stable `code text` primary key such as `islam` or `rajput_bhatti`. Codes are lowercase ASCII, digits and underscores. They appear in API payloads, so they never change once released. |
| Large lookups | `regions` and `cities` use `integer` identity keys because the data set is large. |
| Enumerations | Stored as `text` with a `CHECK` constraint, not as PostgreSQL `ENUM` types. Reason: `sqlx` maps `text` to `String` with no type annotations, arrays are plain `text[]`, and adding a value is a one-line constraint change. In Rust, each enumeration is an `enum` with `#[derive(sqlx::Type)]`, `#[sqlx(type_name = "text", rename_all = "snake_case")]` and matching `serde` renames. |
| Timestamps | `timestamptz`, always UTC. Every mutable table has `created_at` and `updated_at`. `updated_at` is maintained by the `set_updated_at()` trigger. |
| Booleans | Named as a statement: `is_primary`, `has_approved_photo`, `show_last_active`. |
| Phone numbers | E.164 text, for example `+923001234567`. |
| Free text | Always has a length `CHECK`. The API trims and normalises whitespace before saving. |
| Deletion | Users and profiles are never hard-deleted. They are scrubbed and kept as tombstones (section 12). Child rows that only make sense with their parent use `ON DELETE CASCADE`. |
| Pairs | Symmetric pairs (connections) store the two profile ids ordered, `profile_low_id < profile_high_id`, so one pair has one row. |
| Migrations | `apps/api/migrations/NNNN_name.sql`, applied by `sqlx::migrate!` at startup. Never edit a migration after it has been merged; add a new one. |

### 1.1 Migration order

| File | Contents |
|---|---|
| `0001_extensions_and_helpers.sql` | Extensions, `set_updated_at()` |
| `0002_reference_tables.sql` | Section 3 tables |
| `0003_users.sql` | Section 4 tables |
| `0004_profiles.sql` | Section 5 tables |
| `0005_photos_and_verification.sql` | Section 6 tables |
| `0006_interactions.sql` | Section 7 tables |
| `0007_matching.sql` | Section 8 tables |
| `0008_safety.sql` | Section 9 tables |
| `0009_notifications.sql` | Section 10 tables |
| `0010_system.sql` | Section 11 tables |
| `0011_seed_reference_data.sql` | Seed rows from [05-reference-data.md](05-reference-data.md), except countries, regions and cities |
| `0012_seed_geography.sql` | Countries, regions and cities (generated file, see 05 section 12) |
| `0013_seed_app_settings.sql` | Defaults of the operational settings ([03-domain-model.md](03-domain-model.md) section 7) |
| `0014_set_support_email.sql` | Replaces the placeholder support address once the domain was decided ([02-decisions-and-feasibility.md](02-decisions-and-feasibility.md) Q-11) |
| `0015_job_indexes.sql` | Indexes on `jobs` for the scheduler, the retention deletes and the email budget (section 11) |

## 2. Helpers

```sql
-- 0001_extensions_and_helpers.sql
CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE FUNCTION set_updated_at() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END;
$$;
```

For every table that has an `updated_at` column, add this trigger (replace `<table>`):

```sql
CREATE TRIGGER <table>_set_updated_at
    BEFORE UPDATE ON <table>
    FOR EACH ROW EXECUTE FUNCTION set_updated_at();
```

On Azure, `pg_trgm` must be allow-listed in the `azure.extensions` server parameter before the migration runs.

## 3. Reference tables

All reference rows except `regions` and `cities` are loaded into the API's memory at startup (they are small) and served by `GET /v1/reference/bootstrap`. Regions and cities are queried on demand.

```sql
-- 0002_reference_tables.sql

CREATE TABLE countries (
    code        text PRIMARY KEY CHECK (code ~ '^[A-Z]{2}$'),   -- ISO 3166-1 alpha-2
    name        text NOT NULL,
    name_ur     text,
    dial_code   text,                                           -- '+92'
    sort_order  integer NOT NULL DEFAULT 1000,                  -- Pakistan first, then common diaspora countries
    is_active   boolean NOT NULL DEFAULT true
);

CREATE TABLE regions (                                          -- province, state or territory
    id            integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    country_code  text NOT NULL REFERENCES countries (code),
    name          text NOT NULL,
    name_ur       text,
    UNIQUE (country_code, name)
);

CREATE TABLE cities (
    id            integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    country_code  text NOT NULL REFERENCES countries (code),
    region_id     integer REFERENCES regions (id),
    name          text NOT NULL,
    name_ur       text,
    latitude      double precision,
    longitude     double precision,
    population    integer,
    is_major      boolean NOT NULL DEFAULT false                -- shown first in pickers
);
CREATE INDEX cities_country_region_idx ON cities (country_code, region_id);
CREATE INDEX cities_name_trgm_idx ON cities USING gin (name gin_trgm_ops);

CREATE TABLE religions (
    code        text PRIMARY KEY,
    name        text NOT NULL,
    name_ur     text,
    sort_order  integer NOT NULL DEFAULT 100,
    is_active   boolean NOT NULL DEFAULT true
);

CREATE TABLE sects (
    code           text PRIMARY KEY,
    religion_code  text NOT NULL REFERENCES religions (code),
    name           text NOT NULL,
    name_ur        text,
    sort_order     integer NOT NULL DEFAULT 100,
    is_active      boolean NOT NULL DEFAULT true
);
CREATE INDEX sects_religion_idx ON sects (religion_code);

-- Two levels only: a caste (parent_code IS NULL) and its sub-castes (parent_code = caste code).
CREATE TABLE castes (
    code         text PRIMARY KEY,
    parent_code  text REFERENCES castes (code),
    name         text NOT NULL,
    name_ur      text,
    aliases      text[] NOT NULL DEFAULT '{}',                  -- alternative spellings, used by search
    sort_order   integer NOT NULL DEFAULT 100,
    is_active    boolean NOT NULL DEFAULT true
);
CREATE INDEX castes_parent_idx ON castes (parent_code);
CREATE INDEX castes_name_trgm_idx ON castes USING gin (name gin_trgm_ops);

-- "Other" values typed by users. Moderators promote popular ones into `castes`.
CREATE TABLE caste_suggestions (
    id               uuid PRIMARY KEY DEFAULT uuidv7(),
    parent_code      text REFERENCES castes (code),             -- NULL: suggested as a top-level caste
    name             text NOT NULL CHECK (char_length(name) BETWEEN 2 AND 60),
    normalized_name  text NOT NULL,                             -- lowercase, single spaces
    usage_count      integer NOT NULL DEFAULT 1,
    status           text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'promoted', 'rejected')),
    promoted_code    text REFERENCES castes (code),
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX caste_suggestions_unique_idx
    ON caste_suggestions (COALESCE(parent_code, ''), normalized_name);

CREATE TABLE languages (
    code        text PRIMARY KEY,
    name        text NOT NULL,
    name_ur     text,
    sort_order  integer NOT NULL DEFAULT 100,
    is_active   boolean NOT NULL DEFAULT true
);

CREATE TABLE education_levels (
    code        text PRIMARY KEY,
    name        text NOT NULL,
    name_ur     text,
    rank        smallint NOT NULL,                              -- higher is more education, used for "at least" preferences
    sort_order  integer NOT NULL DEFAULT 100,
    is_active   boolean NOT NULL DEFAULT true
);

CREATE TABLE education_fields (
    code        text PRIMARY KEY,
    name        text NOT NULL,
    name_ur     text,
    sort_order  integer NOT NULL DEFAULT 100,
    is_active   boolean NOT NULL DEFAULT true
);

CREATE TABLE profession_categories (
    code        text PRIMARY KEY,
    name        text NOT NULL,
    name_ur     text,
    sort_order  integer NOT NULL DEFAULT 100,
    is_active   boolean NOT NULL DEFAULT true
);

-- Monthly income bands. `rank` is comparable across currencies (same rank is roughly the same purchasing level).
CREATE TABLE income_bands (
    code           text PRIMARY KEY,
    currency_code  text NOT NULL CHECK (currency_code ~ '^[A-Z]{3}$'),
    label          text NOT NULL,
    label_ur       text,
    min_amount     bigint NOT NULL,
    max_amount     bigint,                                      -- NULL: no upper limit
    rank           smallint NOT NULL,
    sort_order     integer NOT NULL DEFAULT 100,
    is_active      boolean NOT NULL DEFAULT true
);

CREATE TABLE hobbies (
    code        text PRIMARY KEY,
    name        text NOT NULL,
    name_ur     text,
    category    text NOT NULL,
    sort_order  integer NOT NULL DEFAULT 100,
    is_active   boolean NOT NULL DEFAULT true
);
```

Rules:

- Reference rows are never deleted. Set `is_active = false` to retire one. Retired rows stay valid on existing profiles but disappear from pickers.
- The two-level limit on `castes` is enforced by the API (a row whose parent has a parent is rejected), not by the database.

## 4. Users and accounts

A `users` row mirrors one Clerk user. It holds identity and account state only. Everything about the marriage candidate lives in `profiles`.

```sql
-- 0003_users.sql

CREATE TABLE users (
    id                     uuid PRIMARY KEY DEFAULT uuidv7(),
    clerk_user_id          text NOT NULL UNIQUE,                -- Clerk "user_..." id, the JWT `sub`
    email                  text,
    email_verified         boolean NOT NULL DEFAULT false,
    phone_e164             text,
    phone_verified         boolean NOT NULL DEFAULT false,
    role                   text NOT NULL DEFAULT 'member'
                           CHECK (role IN ('member', 'moderator', 'admin')),
    status                 text NOT NULL DEFAULT 'active'
                           CHECK (status IN ('active', 'suspended', 'banned', 'deletion_scheduled', 'deleted')),
    status_reason          text,                                -- shown to the user on the blocked screen
    suspended_until        timestamptz,                         -- only for status = 'suspended'
    locale                 text NOT NULL DEFAULT 'en' CHECK (locale IN ('en', 'ur')),
    timezone               text NOT NULL DEFAULT 'Asia/Karachi',
    last_seen_at           timestamptz,
    deletion_requested_at  timestamptz,
    purge_after            timestamptz,                         -- deletion_requested_at + 30 days; may also be set on a banned user (06 section 9)
    deleted_at             timestamptz,
    created_at             timestamptz NOT NULL DEFAULT now(),
    updated_at             timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX users_email_idx ON users (lower(email));
CREATE INDEX users_phone_idx ON users (phone_e164);
CREATE INDEX users_purge_idx ON users (purge_after) WHERE purge_after IS NOT NULL;

-- One row per acceptance of a legal document version.
CREATE TABLE user_consents (
    id           uuid PRIMARY KEY DEFAULT uuidv7(),
    user_id      uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    document     text NOT NULL CHECK (document IN (
                     'terms', 'privacy', 'community_guidelines', 'age_declaration', 'candidate_consent')),
    version      text NOT NULL,                                 -- for example '2026-11-01'
    accepted_at  timestamptz NOT NULL DEFAULT now(),
    ip_address   inet,
    user_agent   text,
    UNIQUE (user_id, document, version)
);

-- Push notification targets.
CREATE TABLE user_devices (
    id            uuid PRIMARY KEY DEFAULT uuidv7(),
    user_id       uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    platform      text NOT NULL CHECK (platform IN ('android', 'web')),
    push_token    text NOT NULL UNIQUE,                         -- FCM registration token
    app_version   text,
    device_model  text,
    last_seen_at  timestamptz NOT NULL DEFAULT now(),
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX user_devices_user_idx ON user_devices (user_id);
```

## 5. Profiles

One user manages exactly one profile at launch (`profiles.user_id` is unique). All interaction tables reference `profiles.id`, never `users.id`, so that lifting this limit later (a parent managing two children) needs no change to those tables.

### 5.1 profiles

All columns except the bookkeeping ones are nullable because the row is created empty at sign-up and filled step by step during onboarding. The constraint `profiles_required_when_submitted` guarantees that a profile cannot leave `draft` with required fields missing.

```sql
-- 0004_profiles.sql

CREATE TABLE profiles (
    id                       uuid PRIMARY KEY DEFAULT uuidv7(),
    user_id                  uuid NOT NULL UNIQUE REFERENCES users (id),
    public_code              text NOT NULL UNIQUE CHECK (public_code ~ '^KR[0-9A-HJKMNP-TV-Z]{8}$'),

    -- lifecycle
    status                   text NOT NULL DEFAULT 'draft' CHECK (status IN (
                                 'draft', 'pending_review', 'changes_requested', 'active',
                                 'paused', 'closed', 'suspended', 'deleted')),
    status_reason            text,                              -- moderator note shown to the owner
    onboarding_step          text NOT NULL DEFAULT 'account_for' CHECK (onboarding_step IN (
                                 'account_for', 'basics', 'community', 'location', 'education_career',
                                 'family', 'lifestyle', 'photos', 'preferences', 'identity', 'review', 'done')),
    onboarding_completed_at  timestamptz,
    first_activated_at       timestamptz,                       -- first time status became 'active'
    paused_at                timestamptz,
    closed_at                timestamptz,
    closed_reason            text CHECK (closed_reason IN (
                                 'found_match_here', 'found_match_elsewhere', 'taking_a_break', 'other')),

    -- who manages the profile
    managed_by               text CHECK (managed_by IN ('self', 'parent', 'sibling', 'relative', 'friend')),
    manager_name             text CHECK (char_length(manager_name) <= 80),

    -- basics
    first_name               text CHECK (char_length(first_name) BETWEEN 2 AND 40),
    last_name                text CHECK (char_length(last_name) BETWEEN 2 AND 40),
    gender                   text CHECK (gender IN ('male', 'female')),
    date_of_birth            date CHECK (date_of_birth > DATE '1930-01-01'),
    marital_status           text CHECK (marital_status IN (
                                 'never_married', 'divorced', 'widowed', 'separated',
                                 'nikah_ended_before_rukhsati', 'married')),
    children_status          text CHECK (children_status IN ('none', 'living_with_me', 'not_living_with_me')),
    children_count           smallint CHECK (children_count BETWEEN 0 AND 15),
    current_wives_count      smallint CHECK (current_wives_count BETWEEN 1 AND 3),   -- only when marital_status = 'married'

    -- appearance and health
    height_cm                smallint CHECK (height_cm BETWEEN 122 AND 213),
    weight_kg                smallint CHECK (weight_kg BETWEEN 30 AND 200),
    complexion               text CHECK (complexion IN ('very_fair', 'fair', 'wheatish', 'brown', 'dark')),
    body_type                text CHECK (body_type IN ('slim', 'average', 'athletic', 'heavy')),
    blood_group              text CHECK (blood_group IN (
                                 'a_pos', 'a_neg', 'b_pos', 'b_neg', 'ab_pos', 'ab_neg', 'o_pos', 'o_neg')),
    disability               text CHECK (disability IN (
                                 'none', 'physical', 'visual', 'hearing', 'speech', 'chronic_illness', 'other')),
    disability_details       text CHECK (char_length(disability_details) <= 300),

    -- religion and community
    religion_code            text REFERENCES religions (code),
    sect_code                text REFERENCES sects (code),
    caste_code               text REFERENCES castes (code),
    sub_caste_code           text REFERENCES castes (code),
    caste_other              text CHECK (char_length(caste_other) BETWEEN 2 AND 60),
    sub_caste_other          text CHECK (char_length(sub_caste_other) BETWEEN 2 AND 60),
    mother_tongue_code       text REFERENCES languages (code),

    -- location
    nationality_code         text REFERENCES countries (code),
    country_code             text REFERENCES countries (code),
    region_id                integer REFERENCES regions (id),
    city_id                  integer REFERENCES cities (id),
    city_other               text CHECK (char_length(city_other) BETWEEN 2 AND 60),
    area                     text CHECK (char_length(area) <= 80),             -- neighbourhood or town
    residency_status         text CHECK (residency_status IN (
                                 'citizen', 'permanent_resident', 'work_visa', 'student_visa',
                                 'dependent_visa', 'visit_visa', 'other')),
    origin_city_id           integer REFERENCES cities (id),                   -- family's home town in Pakistan
    origin_other             text CHECK (char_length(origin_other) <= 60),
    relocation               text CHECK (relocation IN ('not_willing', 'within_country', 'abroad', 'anywhere')),

    -- education and career
    education_level_code     text REFERENCES education_levels (code),
    education_field_code     text REFERENCES education_fields (code),
    degree_title             text CHECK (char_length(degree_title) <= 80),
    institute_name           text CHECK (char_length(institute_name) <= 120),
    employment_type          text CHECK (employment_type IN (
                                 'private_job', 'government_job', 'armed_forces', 'business_owner',
                                 'self_employed', 'student', 'homemaker', 'not_working', 'retired')),
    profession_code          text REFERENCES profession_categories (code),
    job_title                text CHECK (char_length(job_title) <= 80),
    employer_name            text CHECK (char_length(employer_name) <= 120),
    income_band_code         text REFERENCES income_bands (code),

    -- religious practice and lifestyle
    religiosity              text CHECK (religiosity IN (
                                 'very_practising', 'practising', 'moderately_practising', 'not_practising')),
    prayer_frequency         text CHECK (prayer_frequency IN (
                                 'five_times', 'most_prayers', 'sometimes', 'jummah_only', 'rarely')),
    hijab                    text CHECK (hijab IN ('niqab', 'hijab', 'dupatta', 'occasionally', 'none')),
    beard                    text CHECK (beard IN ('full', 'trimmed', 'none')),
    religious_education      text CHECK (religious_education IN ('none', 'nazra', 'hafiz', 'alim')),
    smoking                  text CHECK (smoking IN ('no', 'occasionally', 'yes')),
    living_arrangement       text CHECK (living_arrangement IN ('with_family', 'separate', 'flexible')),
    work_after_marriage      text CHECK (work_after_marriage IN ('yes', 'no', 'flexible')),
    marriage_timeline        text CHECK (marriage_timeline IN (
                                 'within_6_months', 'within_1_year', 'within_2_years', 'not_decided')),
    jahez_stance             text CHECK (jahez_stance IN ('against', 'no_demand', 'family_custom')),

    -- free text (moderated, see 13-safety-and-moderation.md)
    about_me                 text CHECK (char_length(about_me) <= 1500),
    about_me_status          text NOT NULL DEFAULT 'approved'
                             CHECK (about_me_status IN ('approved', 'pending', 'rejected')),

    -- denormalised, maintained by the API
    completeness             smallint NOT NULL DEFAULT 0 CHECK (completeness BETWEEN 0 AND 100),
    has_approved_photo       boolean NOT NULL DEFAULT false,
    is_phone_verified        boolean NOT NULL DEFAULT false,
    is_photo_verified        boolean NOT NULL DEFAULT false,
    is_id_verified           boolean NOT NULL DEFAULT false,
    last_active_at           timestamptz,
    match_stale              boolean NOT NULL DEFAULT true,     -- recommendations must be recomputed
    match_refreshed_at       timestamptz,

    created_at               timestamptz NOT NULL DEFAULT now(),
    updated_at               timestamptz NOT NULL DEFAULT now(),

    CONSTRAINT profiles_required_when_submitted CHECK (
        status IN ('draft', 'deleted')
        OR (
            managed_by IS NOT NULL
            AND first_name IS NOT NULL AND last_name IS NOT NULL
            AND gender IS NOT NULL AND date_of_birth IS NOT NULL
            AND marital_status IS NOT NULL AND height_cm IS NOT NULL
            AND religion_code IS NOT NULL AND mother_tongue_code IS NOT NULL
            AND country_code IS NOT NULL
            AND (city_id IS NOT NULL OR city_other IS NOT NULL)
            AND education_level_code IS NOT NULL AND employment_type IS NOT NULL
        )
    ),
    CONSTRAINT profiles_hijab_only_female CHECK (hijab IS NULL OR gender = 'female'),
    CONSTRAINT profiles_beard_only_male CHECK (beard IS NULL OR gender = 'male'),
    CONSTRAINT profiles_married_only_male CHECK (marital_status <> 'married' OR gender = 'male'),
    CONSTRAINT profiles_wives_count_when_married CHECK (
        (marital_status = 'married') = (current_wives_count IS NOT NULL)
        OR marital_status IS NULL
    ),
    CONSTRAINT profiles_children_consistent CHECK (
        children_status IS NULL
        OR (children_status = 'none' AND COALESCE(children_count, 0) = 0)
        OR (children_status <> 'none' AND children_count >= 1)
    ),
    CONSTRAINT profiles_caste_choice CHECK (caste_code IS NULL OR caste_other IS NULL),
    CONSTRAINT profiles_sub_caste_choice CHECK (sub_caste_code IS NULL OR sub_caste_other IS NULL)
);

-- Discovery: opposite gender, active, most recently active first.
CREATE INDEX profiles_discovery_idx ON profiles (gender, last_active_at DESC) WHERE status = 'active';
CREATE INDEX profiles_dob_idx ON profiles (gender, date_of_birth) WHERE status = 'active';
CREATE INDEX profiles_city_idx ON profiles (city_id) WHERE status = 'active';
CREATE INDEX profiles_country_region_idx ON profiles (country_code, region_id) WHERE status = 'active';
CREATE INDEX profiles_caste_idx ON profiles (caste_code) WHERE status = 'active';
CREATE INDEX profiles_new_idx ON profiles (gender, first_activated_at DESC) WHERE status = 'active';
CREATE INDEX profiles_review_idx ON profiles (updated_at) WHERE status = 'pending_review';
CREATE INDEX profiles_text_review_idx ON profiles (updated_at) WHERE about_me_status = 'pending';
```

Column notes:

| Column | Note |
|---|---|
| `public_code` | Human-friendly id shown on the profile and used by support, for example `KR7F3K2QX9`. `KR` plus 8 characters of Crockford base32 (no I, L, O, U). Generated randomly at row creation; retry on a unique violation. |
| `date_of_birth` | The API rejects anyone younger than 18 on the day of submission. Other members only ever see the computed age. |
| `marital_status = 'married'` | Men only, for a man seeking another marriage. `current_wives_count` is then required and shown on the profile. Such profiles are shown only to women who explicitly accept it (see 10 section 3). |
| `caste_code` / `caste_other` | The caste is optional. The user either picks a row from `castes` or types a value into `caste_other`. Both NULL means "not stated". |
| `city_other` | Used only when the city is missing from `cities`. |
| `origin_city_id` | The family's place of origin ("belongs to"), which Pakistani families often ask about separately from the current city. |
| `completeness` | 0 to 100, recomputed by the API after every profile write (formula in 08 section 6). |
| `last_active_at` | Updated at most once every 5 minutes per profile by API middleware. |

### 5.2 profile_family

```sql
CREATE TABLE profile_family (
    profile_id           uuid PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    father_status        text CHECK (father_status IN ('alive', 'deceased')),
    father_occupation    text CHECK (char_length(father_occupation) <= 80),
    mother_status        text CHECK (mother_status IN ('alive', 'deceased')),
    mother_occupation    text CHECK (char_length(mother_occupation) <= 80),
    brothers_count       smallint CHECK (brothers_count BETWEEN 0 AND 15),
    brothers_married     smallint CHECK (brothers_married BETWEEN 0 AND 15),
    sisters_count        smallint CHECK (sisters_count BETWEEN 0 AND 15),
    sisters_married      smallint CHECK (sisters_married BETWEEN 0 AND 15),
    family_type          text CHECK (family_type IN ('joint', 'nuclear')),
    family_class         text CHECK (family_class IN ('lower_middle', 'middle', 'upper_middle', 'affluent')),
    family_values        text CHECK (family_values IN ('religious', 'traditional', 'moderate', 'liberal')),
    family_country_code  text REFERENCES countries (code),      -- where the family lives, if not with the candidate
    family_city_id       integer REFERENCES cities (id),
    home_ownership       text CHECK (home_ownership IN ('owned', 'rented', 'ancestral', 'employer_provided', 'other')),
    home_type            text CHECK (home_type IN ('house', 'apartment', 'portion', 'other')),
    home_size_value      numeric(7, 2) CHECK (home_size_value > 0),
    home_size_unit       text CHECK (home_size_unit IN ('marla', 'kanal', 'sq_yard', 'sq_ft', 'sq_m')),
    about_family         text CHECK (char_length(about_family) <= 1000),
    about_family_status  text NOT NULL DEFAULT 'approved'
                         CHECK (about_family_status IN ('approved', 'pending', 'rejected')),
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT profile_family_brothers CHECK (brothers_married IS NULL OR brothers_married <= brothers_count),
    CONSTRAINT profile_family_sisters CHECK (sisters_married IS NULL OR sisters_married <= sisters_count),
    CONSTRAINT profile_family_home_size CHECK ((home_size_value IS NULL) = (home_size_unit IS NULL))
);
```

### 5.3 profile_contacts

Private contact details. Never included in a profile response. Another member sees them only through an active `contact_shares` row (section 7.5).

```sql
CREATE TABLE profile_contacts (
    profile_id           uuid PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    phone_e164           text CHECK (phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    whatsapp_e164        text CHECK (whatsapp_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    contact_email        text CHECK (char_length(contact_email) <= 254),
    guardian_name        text CHECK (char_length(guardian_name) <= 80),
    guardian_relation    text CHECK (guardian_relation IN (
                             'father', 'mother', 'brother', 'sister', 'uncle', 'aunt', 'other')),
    guardian_phone_e164  text CHECK (guardian_phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    preferred_contact    text NOT NULL DEFAULT 'self' CHECK (preferred_contact IN ('self', 'guardian')),
    best_time_to_call    text CHECK (char_length(best_time_to_call) <= 80),
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now()
);
```

### 5.4 profile_identity

The identity document number (CNIC, NICOP, POC or passport). This is the most sensitive data in the system.

```sql
CREATE TABLE profile_identity (
    profile_id         uuid PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,
    document_type      text NOT NULL CHECK (document_type IN ('cnic', 'nicop', 'poc', 'passport')),
    number_encrypted   bytea NOT NULL,                          -- 12-byte nonce || AES-256-GCM ciphertext || tag
    number_hash        bytea NOT NULL UNIQUE,                   -- HMAC-SHA256(pepper, namespace || ':' || normalised number), namespaces in 12 section 3
    number_last4       text NOT NULL CHECK (char_length(number_last4) = 4),
    status             text NOT NULL DEFAULT 'unverified'
                       CHECK (status IN ('unverified', 'pending', 'verified', 'rejected')),
    verified_at        timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now()
);
```

Rules:

- The plain number is never stored, logged, returned by any member API or sent to Sentry. The owner sees only `number_last4` (for example `*********1234`).
- `number_encrypted` uses the key in the `IDENTITY_ENCRYPTION_KEY` env variable (32 random bytes, base64). `number_hash` uses the separate `IDENTITY_HASH_PEPPER` env variable. Both are documented in [20-non-functional.md](20-non-functional.md) section 2.
- The unique index on `number_hash` enforces one profile per identity document. A second profile with the same number is rejected with the error `identity_already_registered`.
- The number of a banned user is copied into `banned_identities` (section 9.3) so that a banned person cannot register again.

### 5.5 profile_languages and profile_hobbies

```sql
CREATE TABLE profile_languages (
    profile_id     uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    language_code  text NOT NULL REFERENCES languages (code),
    PRIMARY KEY (profile_id, language_code)
);

CREATE TABLE profile_hobbies (
    profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    hobby_code  text NOT NULL REFERENCES hobbies (code),
    PRIMARY KEY (profile_id, hobby_code)
);
```

Limits enforced by the API: at most 6 additional languages and 10 hobbies per profile. `profile_languages` holds languages spoken besides the mother tongue.

### 5.6 partner_preferences

What the candidate is looking for. One row per profile, created by the first `PUT /v1/me/preferences`, which happens during the `preferences` onboarding step. Until the row exists, the computed defaults of 07 section 12 apply everywhere.

An empty array or a NULL bound means "no preference" for that dimension. Each dimension has an `_importance` column: `must` (dealbreaker, used as a hard filter), `high`, `medium` or `low`. The matching algorithm in [10-matching-and-discovery.md](10-matching-and-discovery.md) defines exactly how these are used.

```sql
CREATE TABLE partner_preferences (
    profile_id                  uuid PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,

    age_min                     smallint NOT NULL DEFAULT 18 CHECK (age_min BETWEEN 18 AND 80),
    age_max                     smallint NOT NULL DEFAULT 80 CHECK (age_max BETWEEN 18 AND 80),
    age_importance              text NOT NULL DEFAULT 'high',

    height_min_cm               smallint CHECK (height_min_cm BETWEEN 122 AND 213),
    height_max_cm               smallint CHECK (height_max_cm BETWEEN 122 AND 213),
    height_importance           text NOT NULL DEFAULT 'low',

    marital_statuses            text[] NOT NULL DEFAULT '{}',   -- values of profiles.marital_status
    marital_status_importance   text NOT NULL DEFAULT 'high',

    children_acceptance         text NOT NULL DEFAULT 'any'
                                CHECK (children_acceptance IN ('any', 'not_living_with_partner', 'none')),
    children_importance         text NOT NULL DEFAULT 'medium',

    religion_codes              text[] NOT NULL DEFAULT '{}',
    religion_importance         text NOT NULL DEFAULT 'must',

    sect_codes                  text[] NOT NULL DEFAULT '{}',
    sect_importance             text NOT NULL DEFAULT 'medium',

    caste_codes                 text[] NOT NULL DEFAULT '{}',   -- top-level caste codes only
    caste_importance            text NOT NULL DEFAULT 'low',

    mother_tongue_codes         text[] NOT NULL DEFAULT '{}',
    mother_tongue_importance    text NOT NULL DEFAULT 'low',

    country_codes               text[] NOT NULL DEFAULT '{}',
    region_ids                  integer[] NOT NULL DEFAULT '{}',
    city_ids                    integer[] NOT NULL DEFAULT '{}',
    location_importance         text NOT NULL DEFAULT 'medium',

    education_min_rank          smallint,                       -- education_levels.rank
    education_importance        text NOT NULL DEFAULT 'medium',

    employment_types            text[] NOT NULL DEFAULT '{}',   -- values of profiles.employment_type
    profession_codes            text[] NOT NULL DEFAULT '{}',
    profession_importance       text NOT NULL DEFAULT 'low',

    income_min_rank             smallint,                       -- income_bands.rank
    income_importance           text NOT NULL DEFAULT 'low',

    religiosity_levels          text[] NOT NULL DEFAULT '{}',   -- values of profiles.religiosity
    religiosity_importance      text NOT NULL DEFAULT 'medium',

    hijab_types                 text[] NOT NULL DEFAULT '{}',   -- used when the candidate seeks a woman
    beard_types                 text[] NOT NULL DEFAULT '{}',   -- used when the candidate seeks a man
    appearance_importance       text NOT NULL DEFAULT 'low',

    family_values               text[] NOT NULL DEFAULT '{}',   -- values of profile_family.family_values
    family_types                text[] NOT NULL DEFAULT '{}',   -- values of profile_family.family_type
    family_importance           text NOT NULL DEFAULT 'low',

    living_arrangements         text[] NOT NULL DEFAULT '{}',   -- values of profiles.living_arrangement
    living_arrangement_importance text NOT NULL DEFAULT 'low',

    work_after_marriage_options text[] NOT NULL DEFAULT '{}',   -- values of profiles.work_after_marriage
    work_after_marriage_importance text NOT NULL DEFAULT 'low',

    smoking_options             text[] NOT NULL DEFAULT '{}',   -- values of profiles.smoking
    smoking_importance          text NOT NULL DEFAULT 'low',

    notes                       text CHECK (char_length(notes) <= 1000),   -- "what I am looking for", shown on the profile
    notes_status                text NOT NULL DEFAULT 'approved'
                                CHECK (notes_status IN ('approved', 'pending', 'rejected')),

    created_at                  timestamptz NOT NULL DEFAULT now(),
    updated_at                  timestamptz NOT NULL DEFAULT now(),

    CONSTRAINT partner_preferences_age_range CHECK (age_min <= age_max),
    CONSTRAINT partner_preferences_height_range CHECK (
        height_min_cm IS NULL OR height_max_cm IS NULL OR height_min_cm <= height_max_cm),
    CONSTRAINT partner_preferences_importance CHECK (
        age_importance                 IN ('must', 'high', 'medium', 'low')
        AND height_importance          IN ('must', 'high', 'medium', 'low')
        AND marital_status_importance  IN ('must', 'high', 'medium', 'low')
        AND children_importance        IN ('must', 'high', 'medium', 'low')
        AND religion_importance        IN ('must', 'high', 'medium', 'low')
        AND sect_importance            IN ('must', 'high', 'medium', 'low')
        AND caste_importance           IN ('must', 'high', 'medium', 'low')
        AND mother_tongue_importance   IN ('must', 'high', 'medium', 'low')
        AND location_importance        IN ('must', 'high', 'medium', 'low')
        AND education_importance       IN ('must', 'high', 'medium', 'low')
        AND profession_importance      IN ('must', 'high', 'medium', 'low')
        AND income_importance          IN ('must', 'high', 'medium', 'low')
        AND religiosity_importance     IN ('must', 'high', 'medium', 'low')
        AND appearance_importance      IN ('must', 'high', 'medium', 'low')
        AND family_importance          IN ('must', 'high', 'medium', 'low')
        AND living_arrangement_importance  IN ('must', 'high', 'medium', 'low')
        AND work_after_marriage_importance IN ('must', 'high', 'medium', 'low')
        AND smoking_importance         IN ('must', 'high', 'medium', 'low')
    )
);
```

The values inside the `text[]` columns are validated by the API against the same lists as the matching `profiles` columns. Array length limits (also API): 30 castes, 20 cities, 20 regions, 20 countries, 20 professions.

### 5.7 profile_privacy

The owner's privacy choices. One row per profile, created with defaults when the profile row is created. The meaning of every value and the full visibility matrix are in [09-privacy-and-visibility.md](09-privacy-and-visibility.md).

```sql
CREATE TABLE profile_privacy (
    profile_id                 uuid PRIMARY KEY REFERENCES profiles (id) ON DELETE CASCADE,

    discovery_visibility       text NOT NULL DEFAULT 'everyone'
                               CHECK (discovery_visibility IN ('everyone', 'preference_match', 'hidden')),
    interest_permission        text NOT NULL DEFAULT 'everyone'
                               CHECK (interest_permission IN ('everyone', 'verified_only', 'preference_match')),

    name_display               text NOT NULL DEFAULT 'first_name_last_initial'
                               CHECK (name_display IN (
                                   'full_name', 'first_name_last_initial', 'first_name_only', 'initials', 'code_only')),
    photo_visibility           text NOT NULL DEFAULT 'members'
                               CHECK (photo_visibility IN (
                                   'members', 'interests_and_connections', 'connections', 'approved_only')),

    caste_visibility           text NOT NULL DEFAULT 'members',
    income_visibility          text NOT NULL DEFAULT 'connections',
    family_visibility          text NOT NULL DEFAULT 'members',
    career_details_visibility  text NOT NULL DEFAULT 'connections',   -- job title, employer, institute
    home_visibility            text NOT NULL DEFAULT 'connections',   -- home ownership, type, size
    area_visibility            text NOT NULL DEFAULT 'connections',   -- neighbourhood (city is always visible)
    health_visibility          text NOT NULL DEFAULT 'connections',   -- disability, blood group

    show_last_active           boolean NOT NULL DEFAULT true,
    show_online_status         boolean NOT NULL DEFAULT true,
    record_my_visits           boolean NOT NULL DEFAULT true,   -- false: browse privately
    send_read_receipts         boolean NOT NULL DEFAULT true,
    allow_photo_requests       boolean NOT NULL DEFAULT true,

    created_at                 timestamptz NOT NULL DEFAULT now(),
    updated_at                 timestamptz NOT NULL DEFAULT now(),

    CONSTRAINT profile_privacy_field_levels CHECK (
        caste_visibility               IN ('members', 'connections', 'nobody')
        AND income_visibility          IN ('members', 'connections', 'nobody')
        AND family_visibility          IN ('members', 'connections', 'nobody')
        AND career_details_visibility  IN ('members', 'connections', 'nobody')
        AND home_visibility            IN ('members', 'connections', 'nobody')
        AND area_visibility            IN ('members', 'connections', 'nobody')
        AND health_visibility          IN ('members', 'connections', 'nobody')
    )
);
```

## 6. Photos and verification

```sql
-- 0005_photos_and_verification.sql

CREATE TABLE profile_photos (
    id                uuid PRIMARY KEY DEFAULT uuidv7(),
    profile_id        uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    status            text NOT NULL DEFAULT 'processing'
                      CHECK (status IN ('processing', 'pending_review', 'approved', 'rejected', 'failed')),
    rejection_reason  text CHECK (rejection_reason IN (
                          'not_a_person', 'face_not_visible', 'group_photo', 'inappropriate',
                          'contains_contact_info', 'low_quality', 'not_the_candidate', 'other')),
    position          smallint NOT NULL DEFAULT 0,              -- display order, 0 first
    is_primary        boolean NOT NULL DEFAULT false,
    upload_key        text NOT NULL,                            -- temporary R2 object written by the client
    key_large         text,                                     -- R2 keys of the processed variants
    key_medium        text,
    key_thumb         text,
    key_blur_medium   text,
    key_blur_thumb    text,
    width             integer,
    height            integer,
    moderation        jsonb,                                    -- raw result of the automated check
    reviewed_by       uuid REFERENCES users (id),
    reviewed_at       timestamptz,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX profile_photos_profile_idx ON profile_photos (profile_id, position);
CREATE UNIQUE INDEX profile_photos_one_primary_idx ON profile_photos (profile_id) WHERE is_primary;
CREATE INDEX profile_photos_review_idx ON profile_photos (created_at) WHERE status = 'pending_review';

-- Per-viewer permission to see photos, used when photo_visibility = 'approved_only'
-- and for explicit requests under the other restricted modes.
CREATE TABLE photo_access (
    id                 uuid PRIMARY KEY DEFAULT uuidv7(),
    owner_profile_id   uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    viewer_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    status             text NOT NULL DEFAULT 'pending'
                       CHECK (status IN ('pending', 'granted', 'denied', 'revoked')),
    decided_at         timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    UNIQUE (owner_profile_id, viewer_profile_id),
    CHECK (owner_profile_id <> viewer_profile_id)
);
CREATE INDEX photo_access_viewer_idx ON photo_access (viewer_profile_id, status);
CREATE INDEX photo_access_owner_pending_idx ON photo_access (owner_profile_id, created_at DESC) WHERE status = 'pending';

-- A request for a moderator to verify identity documents or a live selfie.
CREATE TABLE verification_requests (
    id                 uuid PRIMARY KEY DEFAULT uuidv7(),
    profile_id         uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    kind               text NOT NULL CHECK (kind IN ('id_document', 'selfie')),
    status             text NOT NULL DEFAULT 'pending'
                       CHECK (status IN ('pending', 'approved', 'rejected', 'cancelled')),
    front_key          text,                                    -- id_document: front of the card
    back_key           text,                                    -- id_document: back of the card
    selfie_key         text,                                    -- both kinds: live selfie
    gesture            text CHECK (gesture IN ('peace_sign', 'thumbs_up', 'open_palm', 'hand_on_head')),
    rejection_reason   text CHECK (rejection_reason IN (
                           'unreadable', 'document_mismatch', 'face_mismatch', 'gesture_missing',
                           'expired_document', 'underage', 'suspected_fraud', 'other')),
    reviewer_note      text,
    reviewed_by        uuid REFERENCES users (id),
    reviewed_at        timestamptz,
    media_purge_after  timestamptz,                             -- images are deleted from R2 after this time
    media_purged_at    timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX verification_requests_profile_idx ON verification_requests (profile_id, created_at DESC);
CREATE INDEX verification_requests_queue_idx ON verification_requests (created_at) WHERE status = 'pending';
CREATE UNIQUE INDEX verification_requests_one_pending_idx
    ON verification_requests (profile_id, kind) WHERE status = 'pending';
CREATE INDEX verification_requests_purge_idx
    ON verification_requests (media_purge_after) WHERE media_purged_at IS NULL;
```

Rules:

- At most 6 photos per profile that are not `rejected` or `failed` (API rule).
- Exactly one `approved` photo is primary when at least one approved photo exists. `profiles.has_approved_photo` mirrors this.
- R2 key layout is defined in 08 section 5.

## 7. Interactions

```sql
-- 0006_interactions.sql
```

### 7.1 interests

An interest is a rishta request from one profile to another.

```sql
CREATE TABLE interests (
    id                   uuid PRIMARY KEY DEFAULT uuidv7(),
    sender_profile_id    uuid NOT NULL REFERENCES profiles (id),
    receiver_profile_id  uuid NOT NULL REFERENCES profiles (id),
    status               text NOT NULL DEFAULT 'pending'
                         CHECK (status IN ('pending', 'accepted', 'declined', 'withdrawn', 'expired')),
    message              text CHECK (char_length(message) <= 300),
    compat_score         smallint CHECK (compat_score BETWEEN 0 AND 100),   -- snapshot at send time
    seen_at              timestamptz,                           -- receiver opened it
    responded_at         timestamptz,
    expires_at           timestamptz NOT NULL,                  -- created_at + 21 days; set to now() when expired early (03 section 4.7)
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now(),
    CHECK (sender_profile_id <> receiver_profile_id)
);
CREATE UNIQUE INDEX interests_one_pending_idx
    ON interests (sender_profile_id, receiver_profile_id) WHERE status = 'pending';
CREATE INDEX interests_received_idx ON interests (receiver_profile_id, status, created_at DESC);
CREATE INDEX interests_sent_idx ON interests (sender_profile_id, status, created_at DESC);
CREATE INDEX interests_expiry_idx ON interests (expires_at) WHERE status = 'pending';
```

### 7.2 connections and connection_members

A connection is created when an interest is accepted. It is the container for the chat.

```sql
CREATE TABLE connections (
    id                   uuid PRIMARY KEY DEFAULT uuidv7(),
    profile_low_id       uuid NOT NULL REFERENCES profiles (id),
    profile_high_id      uuid NOT NULL REFERENCES profiles (id),
    interest_id          uuid NOT NULL REFERENCES interests (id),
    status               text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'ended')),
    stage                text NOT NULL DEFAULT 'chatting'
                         CHECK (stage IN ('chatting', 'families_talking', 'engaged', 'nikah_done')),
    stage_updated_at     timestamptz NOT NULL DEFAULT now(),
    ended_by_profile_id  uuid REFERENCES profiles (id),
    ended_reason         text CHECK (ended_reason IN (
                             'not_compatible', 'family_declined', 'no_response', 'found_someone_else',
                             'inappropriate_behaviour', 'blocked', 'account_closed', 'other')),
    ended_at             timestamptz,
    last_message_at      timestamptz,
    last_message_preview text,                                  -- first 80 characters, for the chat list
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now(),
    CHECK (profile_low_id < profile_high_id)
);
CREATE UNIQUE INDEX connections_one_active_idx
    ON connections (profile_low_id, profile_high_id) WHERE status = 'active';

-- Per-member state of a connection. Two rows per connection.
CREATE TABLE connection_members (
    connection_id         uuid NOT NULL REFERENCES connections (id) ON DELETE CASCADE,
    profile_id            uuid NOT NULL REFERENCES profiles (id),
    last_read_message_id  uuid,
    last_read_at          timestamptz,
    unread_count          integer NOT NULL DEFAULT 0,
    is_muted              boolean NOT NULL DEFAULT false,
    is_archived           boolean NOT NULL DEFAULT false,
    created_at            timestamptz NOT NULL DEFAULT now(),
    updated_at            timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (connection_id, profile_id)
);
CREATE INDEX connection_members_profile_idx ON connection_members (profile_id);
```

### 7.3 messages

```sql
CREATE TABLE messages (
    id                 uuid PRIMARY KEY,                        -- UUIDv7 from the API, so ids sort by time
    connection_id      uuid NOT NULL REFERENCES connections (id) ON DELETE CASCADE,
    sender_profile_id  uuid REFERENCES profiles (id),           -- NULL for system messages
    kind               text NOT NULL DEFAULT 'text' CHECK (kind IN ('text', 'system')),
    body               text CHECK (char_length(body) <= 2000),
    system_event       text CHECK (system_event IN (
                           'connected', 'contact_shared', 'contact_share_revoked',
                           'stage_proposed', 'stage_confirmed', 'stage_declined', 'connection_ended')),
    system_data        jsonb,
    client_message_id  text CHECK (char_length(client_message_id) <= 64),   -- idempotency key from the client
    safety_flag        text CHECK (safety_flag IN ('money', 'off_platform', 'contact_info')),   -- matched a safety pattern (13 section 5)
    deleted_at         timestamptz,                             -- sender removed it; body is cleared
    created_at         timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT messages_kind_shape CHECK (
        (kind = 'text' AND sender_profile_id IS NOT NULL AND system_event IS NULL)
        OR (kind = 'system' AND system_event IS NOT NULL)
    )
);
CREATE INDEX messages_connection_idx ON messages (connection_id, id DESC);
CREATE UNIQUE INDEX messages_idempotency_idx
    ON messages (connection_id, sender_profile_id, client_message_id) WHERE client_message_id IS NOT NULL;
```

Image and voice messages are a later phase (see [21-implementation-roadmap.md](21-implementation-roadmap.md)). When added, extend the `kind` check and add an `attachment_key` column.

### 7.4 connection_stage_proposals

Moving a connection forward (for example to `engaged`) needs both sides to agree.

```sql
CREATE TABLE connection_stage_proposals (
    id                      uuid PRIMARY KEY DEFAULT uuidv7(),
    connection_id           uuid NOT NULL REFERENCES connections (id) ON DELETE CASCADE,
    proposed_by_profile_id  uuid NOT NULL REFERENCES profiles (id),
    stage                   text NOT NULL CHECK (stage IN ('families_talking', 'engaged', 'nikah_done')),
    status                  text NOT NULL DEFAULT 'pending'
                            CHECK (status IN ('pending', 'confirmed', 'declined', 'cancelled')),
    responded_at            timestamptz,
    created_at              timestamptz NOT NULL DEFAULT now(),
    updated_at              timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX connection_stage_proposals_one_pending_idx
    ON connection_stage_proposals (connection_id) WHERE status = 'pending';
```

### 7.5 contact_shares

A member's explicit decision to reveal contact details to one connection.

```sql
CREATE TABLE contact_shares (
    id                 uuid PRIMARY KEY DEFAULT uuidv7(),
    connection_id      uuid NOT NULL REFERENCES connections (id) ON DELETE CASCADE,
    sharer_profile_id  uuid NOT NULL REFERENCES profiles (id),
    share_phone        boolean NOT NULL DEFAULT false,
    share_whatsapp     boolean NOT NULL DEFAULT false,
    share_email        boolean NOT NULL DEFAULT false,
    share_guardian     boolean NOT NULL DEFAULT false,
    status             text NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'revoked')),
    revoked_at         timestamptz,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    UNIQUE (connection_id, sharer_profile_id),
    CHECK (share_phone OR share_whatsapp OR share_email OR share_guardian)
);
```

### 7.6 shortlists, passes, blocks

```sql
-- Private bookmarks. The target is never told.
CREATE TABLE shortlists (
    profile_id         uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    target_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    note               text CHECK (char_length(note) <= 300),
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (profile_id, target_profile_id),
    CHECK (profile_id <> target_profile_id)
);
CREATE INDEX shortlists_list_idx ON shortlists (profile_id, created_at DESC);

-- "Not interested": hides the target from the member's recommendations and searches.
CREATE TABLE passes (
    profile_id         uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    target_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    expires_at         timestamptz NOT NULL,                    -- created_at + 180 days
    created_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (profile_id, target_profile_id),
    CHECK (profile_id <> target_profile_id)
);

-- Blocks hide both profiles from each other everywhere.
CREATE TABLE blocks (
    blocker_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    blocked_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    created_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (blocker_profile_id, blocked_profile_id),
    CHECK (blocker_profile_id <> blocked_profile_id)
);
CREATE INDEX blocks_blocked_idx ON blocks (blocked_profile_id);
```

### 7.7 profile_views and saved_searches

```sql
-- One row per viewer, viewed profile and day.
CREATE TABLE profile_views (
    viewer_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    viewed_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    viewed_on          date NOT NULL,
    view_count         integer NOT NULL DEFAULT 1,
    is_private         boolean NOT NULL DEFAULT false,          -- viewer had record_my_visits = false
    last_viewed_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (viewer_profile_id, viewed_profile_id, viewed_on)
);
CREATE INDEX profile_views_viewed_idx ON profile_views (viewed_profile_id, last_viewed_at DESC) WHERE NOT is_private;
CREATE INDEX profile_views_viewer_idx ON profile_views (viewer_profile_id, last_viewed_at DESC);

CREATE TABLE saved_searches (
    id                uuid PRIMARY KEY DEFAULT uuidv7(),
    profile_id        uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    name              text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 60),
    filters           jsonb NOT NULL,                           -- the SearchFilters object from 15-api-contract.md
    notify_new        boolean NOT NULL DEFAULT false,
    last_notified_at  timestamptz,
    created_at        timestamptz NOT NULL DEFAULT now(),
    updated_at        timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX saved_searches_profile_idx ON saved_searches (profile_id);
```

At most 10 saved searches per profile (API rule).

## 8. Matching

```sql
-- 0007_matching.sql

-- Cached recommendations for one profile. Rebuilt as a whole (delete then insert) by the matching job.
CREATE TABLE match_recommendations (
    profile_id            uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    candidate_profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    compat                smallint NOT NULL CHECK (compat BETWEEN 0 AND 100),   -- shown as "N% match"
    rank_score            real NOT NULL,                                        -- ordering only, never shown
    reasons               text[] NOT NULL DEFAULT '{}',                         -- reason codes, see 10 section 7
    shown_count           smallint NOT NULL DEFAULT 0,
    last_shown_at         timestamptz,
    computed_at           timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (profile_id, candidate_profile_id)
);
CREATE INDEX match_recommendations_rank_idx ON match_recommendations (profile_id, rank_score DESC);

-- Daily counters used for limits (interests per day and so on).
CREATE TABLE usage_counters (
    profile_id  uuid NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
    counter     text NOT NULL CHECK (counter IN (
                    'interests_sent', 'profiles_viewed', 'photo_requests_sent', 'messages_sent', 'reports_filed')),
    day         date NOT NULL,                                  -- in Asia/Karachi
    count       integer NOT NULL DEFAULT 0,
    PRIMARY KEY (profile_id, counter, day)
);
```

## 9. Safety and moderation

```sql
-- 0008_safety.sql
```

### 9.1 reports

```sql
CREATE TABLE reports (
    id                   uuid PRIMARY KEY DEFAULT uuidv7(),
    source               text NOT NULL DEFAULT 'member' CHECK (source IN ('member', 'system')),
    reporter_profile_id  uuid REFERENCES profiles (id),         -- NULL for system-generated reports
    target_profile_id    uuid NOT NULL REFERENCES profiles (id),
    subject_type         text NOT NULL CHECK (subject_type IN ('profile', 'photo', 'message')),
    photo_id             uuid REFERENCES profile_photos (id) ON DELETE SET NULL,
    message_id           uuid REFERENCES messages (id) ON DELETE SET NULL,
    reason               text NOT NULL CHECK (reason IN (
                             'fake_profile', 'already_married', 'misleading_information', 'inappropriate_photo',
                             'harassment', 'asking_for_money', 'marriage_bureau_or_agent', 'underage',
                             'impersonation', 'offensive_content', 'other')),
    details              text CHECK (char_length(details) <= 1000),
    context              jsonb,                                 -- snapshot of the reported content (13 section 6)
    status               text NOT NULL DEFAULT 'open'
                         CHECK (status IN ('open', 'in_review', 'actioned', 'dismissed')),
    resolution_note      text,
    handled_by           uuid REFERENCES users (id),
    handled_at           timestamptz,
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now(),
    CHECK (reporter_profile_id IS NULL OR reporter_profile_id <> target_profile_id),
    CHECK ((source = 'member') = (reporter_profile_id IS NOT NULL))
);
CREATE INDEX reports_queue_idx ON reports (created_at) WHERE status IN ('open', 'in_review');
CREATE INDEX reports_target_idx ON reports (target_profile_id, created_at DESC);
CREATE INDEX reports_reporter_idx ON reports (reporter_profile_id, created_at DESC);
```

### 9.2 sanctions

```sql
CREATE TABLE sanctions (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    user_id     uuid NOT NULL REFERENCES users (id),
    type        text NOT NULL CHECK (type IN ('warning', 'suspension', 'ban')),
    reason      text NOT NULL CHECK (char_length(reason) BETWEEN 3 AND 500),   -- shown to the user
    report_id   uuid REFERENCES reports (id),
    starts_at   timestamptz NOT NULL DEFAULT now(),
    ends_at     timestamptz,                                    -- suspension only
    created_by  uuid REFERENCES users (id),                     -- NULL when the system applied it (06 section 8)
    revoked_at  timestamptz,
    revoked_by  uuid REFERENCES users (id),
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX sanctions_user_idx ON sanctions (user_id, created_at DESC);
```

### 9.3 banned_identities

```sql
-- Hashes of identifiers that may not register again.
CREATE TABLE banned_identities (
    id          uuid PRIMARY KEY DEFAULT uuidv7(),
    kind        text NOT NULL CHECK (kind IN ('identity_document', 'phone', 'email')),
    value_hash  bytea NOT NULL,                                 -- HMAC-SHA256 with IDENTITY_HASH_PEPPER
    reason      text,
    created_by  uuid REFERENCES users (id),
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (kind, value_hash)
);
```

### 9.4 admin_audit_log

```sql
-- Append-only record of every moderator and admin action.
CREATE TABLE admin_audit_log (
    id             uuid PRIMARY KEY DEFAULT uuidv7(),
    actor_user_id  uuid NOT NULL REFERENCES users (id),
    action         text NOT NULL,                               -- action codes are listed in 18-admin-console.md
    target_type    text NOT NULL CHECK (target_type IN (
                       'user', 'profile', 'photo', 'verification_request', 'report',
                       'caste', 'caste_suggestion', 'app_setting', 'app_release')),
    target_id      text NOT NULL,                               -- uuid or code, as text
    details        jsonb NOT NULL DEFAULT '{}',
    created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX admin_audit_log_target_idx ON admin_audit_log (target_type, target_id, created_at DESC);
CREATE INDEX admin_audit_log_actor_idx ON admin_audit_log (actor_user_id, created_at DESC);
```

## 10. Notifications

```sql
-- 0009_notifications.sql

-- In-app notification feed. The client renders the text from `type` and `data`.
CREATE TABLE notifications (
    id                uuid PRIMARY KEY DEFAULT uuidv7(),
    user_id           uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    type              text NOT NULL CHECK (type IN (
                          'interest_received', 'interest_accepted',
                          'photo_request_received', 'photo_request_granted',
                          'contact_shared', 'stage_proposed', 'stage_confirmed',
                          'profile_approved', 'profile_changes_requested',
                          'photo_approved', 'photo_rejected', 'text_rejected',
                          'verification_approved', 'verification_rejected',
                          'new_matches', 'profile_views_summary',
                          'account_warning', 'announcement')),
    actor_profile_id  uuid REFERENCES profiles (id) ON DELETE CASCADE,   -- who caused it, if a member
    data              jsonb NOT NULL DEFAULT '{}',              -- shape per type in 14-notifications.md
    read_at           timestamptz,
    created_at        timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX notifications_feed_idx ON notifications (user_id, created_at DESC);
CREATE INDEX notifications_unread_idx ON notifications (user_id) WHERE read_at IS NULL;

CREATE TABLE notification_preferences (
    user_id              uuid PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    push_interests       boolean NOT NULL DEFAULT true,
    push_messages        boolean NOT NULL DEFAULT true,
    push_photo_requests  boolean NOT NULL DEFAULT true,
    push_profile_views   boolean NOT NULL DEFAULT false,
    push_matches         boolean NOT NULL DEFAULT true,
    email_interests      boolean NOT NULL DEFAULT true,
    email_messages       boolean NOT NULL DEFAULT false,
    email_match_digest   text NOT NULL DEFAULT 'weekly' CHECK (email_match_digest IN ('off', 'daily', 'weekly')),
    email_announcements  boolean NOT NULL DEFAULT true,
    quiet_hours_start    time,                                  -- in users.timezone; NULL: no quiet hours
    quiet_hours_end      time,
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now(),
    CHECK ((quiet_hours_start IS NULL) = (quiet_hours_end IS NULL))
);
```

New chat messages do not create `notifications` rows. Unread chat is tracked by `connection_members.unread_count` and shown as a badge on the Chats tab.

## 11. System tables

```sql
-- 0010_system.sql

-- Background job queue, claimed with FOR UPDATE SKIP LOCKED (see 19-jobs-and-realtime.md).
CREATE TABLE jobs (
    id            uuid PRIMARY KEY DEFAULT uuidv7(),
    kind          text NOT NULL,                                -- job kinds are listed in 19 section 2
    payload       jsonb NOT NULL DEFAULT '{}',
    status        text NOT NULL DEFAULT 'queued'
                  CHECK (status IN ('queued', 'running', 'succeeded', 'dead')),   -- a failed attempt goes back to queued, or to dead after max_attempts
    run_at        timestamptz NOT NULL DEFAULT now(),
    attempts      smallint NOT NULL DEFAULT 0,
    max_attempts  smallint NOT NULL DEFAULT 5,
    dedupe_key    text,                                         -- optional: at most one queued job per key
    locked_at     timestamptz,
    last_error    text,
    finished_at   timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX jobs_claim_idx ON jobs (run_at) WHERE status = 'queued';
CREATE UNIQUE INDEX jobs_dedupe_idx ON jobs (kind, dedupe_key) WHERE status = 'queued' AND dedupe_key IS NOT NULL;

-- Added by 0015_job_indexes.sql.
-- Jobs with a key in any status (jobs_dedupe_idx holds only queued ones): the scheduler's
-- "already ran" check (19 section 3.2) and the superseded check (19 section 1.5).
CREATE INDEX jobs_key_idx ON jobs (kind, dedupe_key) WHERE dedupe_key IS NOT NULL;
-- Finished jobs, for the retention deletes (section 12).
CREATE INDEX jobs_finished_idx ON jobs (status, finished_at) WHERE status IN ('succeeded', 'dead');
-- Emails actually sent, for the daily email budget (14 section 5.2): at most about 95 a day.
CREATE INDEX jobs_emails_sent_idx ON jobs (finished_at)
    WHERE kind = 'send_email' AND status = 'succeeded' AND last_error IS NULL;

-- Clerk webhook deliveries already handled (idempotency).
CREATE TABLE webhook_events (
    id            text PRIMARY KEY,                             -- the `svix-id` header
    source        text NOT NULL CHECK (source IN ('clerk')),
    event_type    text NOT NULL,
    received_at   timestamptz NOT NULL DEFAULT now()
);

-- Operational settings that admins can change without a deploy. Keys and defaults: 03 section 7.
CREATE TABLE app_settings (
    key         text PRIMARY KEY,
    value       jsonb NOT NULL,
    updated_by  uuid REFERENCES users (id),
    updated_at  timestamptz NOT NULL DEFAULT now()
);

-- Published Android builds, used by the in-app update prompt.
CREATE TABLE app_releases (
    id                          uuid PRIMARY KEY DEFAULT uuidv7(),
    platform                    text NOT NULL CHECK (platform IN ('android')),
    version_code                integer NOT NULL,
    version_name                text NOT NULL,
    min_supported_version_code  integer NOT NULL,               -- older builds must update before continuing
    download_url                text NOT NULL,
    release_notes               text,
    released_at                 timestamptz NOT NULL DEFAULT now(),
    UNIQUE (platform, version_code)
);

-- "Download my data" requests.
CREATE TABLE data_exports (
    id            uuid PRIMARY KEY DEFAULT uuidv7(),
    user_id       uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    status        text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'ready', 'failed', 'expired')),
    file_key      text,                                         -- R2 key of the JSON archive
    expires_at    timestamptz,                                  -- ready_at + 7 days
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX data_exports_user_idx ON data_exports (user_id, created_at DESC);
```

## 12. Deletion and retention

Accounts are scrubbed, not removed, so that other members' chat history and moderation records keep valid foreign keys.

When the purge job processes a user whose `purge_after` has passed (see 06 section 9), it runs these steps in one transaction and then deletes the R2 objects:

| Step | Action |
|---|---|
| 1 | Delete rows owned by the profile in: `profile_family`, `profile_contacts`, `profile_identity`, `profile_languages`, `profile_hobbies`, `partner_preferences`, `profile_privacy`, `profile_photos`, `photo_access` (both directions), `verification_requests`, `shortlists` (both directions), `passes` (both directions), `blocks` (both directions), `profile_views` (both directions), `saved_searches`, `match_recommendations` (both directions), `usage_counters`. |
| 2 | In `profiles`: set `status = 'deleted'` and set every column from `managed_by` down to `about_me` to NULL, except `gender`. Keep `id`, `user_id`, `public_code`, `gender` and the timestamps. |
| 3 | End every active connection of the profile with `ended_reason = 'account_closed'`. Set `deleted_at = now()` and `body = NULL` on every message the profile sent. The other member sees "Member no longer available" and "Message removed". |
| 4 | Mark pending interests in both directions as `expired`. |
| 5 | Delete `notifications`, `notification_preferences`, `user_devices`, `data_exports` for the user. Keep `user_consents`, `reports`, `sanctions` and `admin_audit_log`. |
| 6 | In `users`: set `status = 'deleted'`, `deleted_at = now()`, and set `email`, `phone_e164`, `status_reason` to NULL. Replace `clerk_user_id` with `'deleted:' || id` so the unique constraint still holds. |
| 7 | Delete the Clerk user through the Clerk Backend API, then delete every R2 object under the profile's prefixes. |

Retention periods:

| Data | Kept for |
|---|---|
| Account in `deletion_scheduled` | 30 days, then purged. Signing in during this time offers to cancel the deletion. |
| Messages of an ended connection | Until either member is purged, at most 12 months after the connection ended, then deleted by the cleanup job. |
| Verification images in R2 | 30 days after the decision (`media_purge_after`), then deleted. The decision itself is kept. |
| Temporary uploads never confirmed | 24 hours. |
| `profile_views` | 90 days. |
| `notifications` | 90 days. |
| `match_recommendations` | Replaced on each refresh; rows older than 14 days are deleted. |
| `usage_counters` | 30 days. |
| `jobs` in `succeeded` | 7 days. `dead` jobs: 30 days. |
| `webhook_events` | 30 days. |
| `reports`, `sanctions`, `admin_audit_log`, `banned_identities`, `user_consents` | 2 years after the account is purged. |

## 13. Table index

| Table | Section | Purpose |
|---|---|---|
| `admin_audit_log` | 9.4 | Moderator and admin actions |
| `app_releases` | 11 | Android versions for the update prompt |
| `app_settings` | 11 | Runtime settings |
| `banned_identities` | 9.3 | Identifiers that may not register again |
| `blocks` | 7.6 | Member blocks |
| `caste_suggestions` | 3 | User-typed castes awaiting promotion |
| `castes` | 3 | Castes and sub-castes |
| `cities` | 3 | Cities |
| `connection_members` | 7.2 | Per-member chat state |
| `connection_stage_proposals` | 7.4 | Proposals to move a connection forward |
| `connections` | 7.2 | Accepted interests, the chat container |
| `contact_shares` | 7.5 | Contact details revealed to a connection |
| `countries` | 3 | Countries |
| `data_exports` | 11 | Data download requests |
| `education_fields` | 3 | Fields of study |
| `education_levels` | 3 | Education levels with rank |
| `hobbies` | 3 | Hobbies and interests |
| `income_bands` | 3 | Monthly income bands |
| `interests` | 7.1 | Rishta requests |
| `jobs` | 11 | Background job queue |
| `languages` | 3 | Languages |
| `match_recommendations` | 8 | Cached recommendations |
| `messages` | 7.3 | Chat messages |
| `notification_preferences` | 10 | Notification choices |
| `notifications` | 10 | In-app notification feed |
| `partner_preferences` | 5.6 | What the candidate is looking for |
| `passes` | 7.6 | "Not interested" marks |
| `photo_access` | 6 | Per-viewer photo permission |
| `profession_categories` | 3 | Professions |
| `profile_contacts` | 5.3 | Private contact details |
| `profile_family` | 5.2 | Family and home details |
| `profile_hobbies` | 5.5 | Hobbies of a profile |
| `profile_identity` | 5.4 | Encrypted identity document number |
| `profile_languages` | 5.5 | Languages of a profile |
| `profile_photos` | 6 | Photos |
| `profile_privacy` | 5.7 | Privacy settings |
| `profile_views` | 7.7 | Who viewed whom |
| `profiles` | 5.1 | The marriage candidate |
| `regions` | 3 | Provinces and states |
| `religions` | 3 | Religions |
| `reports` | 9.1 | Member reports |
| `sanctions` | 9.2 | Warnings, suspensions and bans |
| `saved_searches` | 7.7 | Saved search filters |
| `sects` | 3 | Sects |
| `shortlists` | 7.6 | Private bookmarks |
| `usage_counters` | 8 | Daily limit counters |
| `user_consents` | 4 | Legal acceptances |
| `user_devices` | 4 | Push tokens |
| `users` | 4 | Accounts (Clerk mirror) |
| `verification_requests` | 6 | Identity and selfie verification |
| `webhook_events` | 11 | Processed webhook ids |
