-- Opt-in face recognizers (docs/faces.md, "Better recognizers, opt in"): FACES_RECOGNIZER=arcface-mbf or arcface-r50 fingerprints faces with a
-- 512-dimension ArcFace network instead of SFace's 128. Each model has its own partial HNSW index, the same shape as 0029's: an index only
-- ever holds one model's vectors, and the dimension is checked when a row is written. Queries repeat the expression and the predicate with
-- the model's own dimension (`cyanotype_core::faces::Model`).
-- Only indexes: no row is rewritten and nothing is scanned here; the indexes stay empty until an owner opts in and the worker scans.
CREATE INDEX faces_yunet2026may_arcface_mbf_w600k_hnsw ON faces
    USING hnsw ((embedding::halfvec(512)) halfvec_cosine_ops) WITH (m = 16, ef_construction = 64)
    WHERE model = 'yunet2026may-arcface-mbf-w600k';
CREATE INDEX faces_yunet2026may_arcface_r50_w600k_hnsw ON faces
    USING hnsw ((embedding::halfvec(512)) halfvec_cosine_ops) WITH (m = 16, ef_construction = 64)
    WHERE model = 'yunet2026may-arcface-r50-w600k';
