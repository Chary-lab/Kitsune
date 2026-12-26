# Documentación de Kitsune

Índice central de la documentación del proyecto:

- [README.md](../README.md) — inicio, arquitectura, compilación, uso del harness y Data Flywheel.
- [GUIA-INTERFAZ.md](GUIA-INTERFAZ.md) — interfaz GPUI, sesiones, menciones `@`, atajos y ajustes.
- [ENTRENAMIENTO-UNSLOTH-QWEN3.5.md](ENTRENAMIENTO-UNSLOTH-QWEN3.5.md) — guía operativa del entrenamiento del modelo local con Unsloth.
- [brain-pipeline/README.md](../brain-pipeline/README.md) — pipeline de datos, deduplicación, entrenamiento y publicación.
- [brain-pipeline/kaggle/README.md](../brain-pipeline/kaggle/README.md) — kernel de Kaggle para el entrenamiento semanal.

> El modelo local descarga por defecto el repo comunitario del Flywheel `recargarcod1/Kitsune-0.8B-GGUF` (nombre estable sin versión; SemVer actual `1.1.0` en `version.json`, auto-actualizable); la base limpia `unsloth/Qwen3.5-0.8B-GGUF` queda como fallback o puede forzarse con `KITSUNE_MODEL_REPO`.
