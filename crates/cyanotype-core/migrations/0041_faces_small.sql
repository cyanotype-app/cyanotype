-- Small faces, opt in (docs/faces.md, "Small faces, opt in"): FACES_SMALL_FACES=1 makes the worker look for faces too small for the preview pass
-- in a larger picture decoded from the original, after the normal `faces` job of the photo. Nothing is rewritten and nothing is queued here.
--
--  * faces.small: the face was found, or got its fingerprint, by that pass (false for everything that exists). Lets an owner who switches the pass
--    off again take its faces out (docs/faces.md) and lets the admin card count them.
--  * face_scans.small_version: the version of the small-face pass this photo has been through (NULL: not yet, and every scan that exists). It is not
--    `version`: flipping the setting never rescans the preview, and a normal rescan of the photo (new model, a rotate or crop) clears it,
--    because that scan replaces the faces the small pass added to. `small_faces` counts what it added or upgraded; `small_note` says why it did
--    not look (an edited photo, an original no bigger than the preview needs, a file that has no cheap decode), NULL when it did.
ALTER TABLE faces ADD COLUMN small boolean NOT NULL DEFAULT false;
ALTER TABLE face_scans
    ADD COLUMN small_version integer,
    ADD COLUMN small_faces integer,
    ADD COLUMN small_note text;
