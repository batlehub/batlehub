-- RFC 0055 §15 r18: why a version was yanked, served beside `yanked`.
-- Nullable, so every existing row reads it as no reason. The project has no
-- down migrations; the reverse is
--   ALTER TABLE local_packages DROP COLUMN IF EXISTS yank_reason;
ALTER TABLE local_packages ADD COLUMN IF NOT EXISTS yank_reason TEXT;
