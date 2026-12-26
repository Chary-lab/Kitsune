# Entrenamiento de Qwen3.5-0.8B con Unsloth — Guía operativa de Kitsune

> **Consultar SIEMPRE antes de tocar** `brain-pipeline/scripts/2_entrenar.py`,
> `brain-pipeline/kaggle/kaggle_train.py`, `brain-pipeline/requirements-train.txt` o cualquier
> hiperparámetro del Data Flywheel. Resume los consejos y tutoriales oficiales de Unsloth para
> **Qwen3.5-0.8B** y fija la configuración con la que Kitsune entrena su modelo local.
>
> Fuentes oficiales consultadas el **2026-12-25** (enlaces en la sección 9). Si Unsloth publica
> una versión nueva, revisa primero la guía de fine-tuning de Qwen3.5 y el notebook oficial.

---

## 0. Checklist rápido (reglas de oro)

- [ ] **Base limpia** `unsloth/Qwen3.5-0.8B` en **cada** entrenamiento (nunca partir del modelo ya
      ajustado; el historial se conserva con *replay* `curated/**`).
- [ ] **LoRA 16-bit** (`load_in_4bit=False`, `load_in_16bit=True`). Unsloth **no recomienda QLoRA
      4-bit** en Qwen3.5 (ni denso ni MoE). Con 0.8B solo necesita ~3 GB de VRAM.
- [ ] **`transformers` v5** (`>=5.2,<6`) y `tokenizers` 0.22–0.23; `trl==0.22.2`;
      `unsloth` + `unsloth_zoo` actualizados; `torchao>=0.16.0`; ejecutar
      `unsloth install-kernels`.
- [ ] **`use_gradient_checkpointing="unsloth"`** (ahorra ~30% de VRAM y soporta contexto largo).
- [ ] **LoRA**: `r=16`, `lora_alpha=16`, `lora_dropout=0`, `bias="none"`, `random_state=3407`,
      `use_rslora=False`, `loftq_config=None`, y `target_modules` en **las 7 capas lineales**
      (`q_proj, k_proj, v_proj, o_proj, gate_proj, up_proj, down_proj`).
- [ ] **SFT**: 1 época, batch efectivo **16** (`per_device_train_batch_size=2` ×
      `gradient_accumulation_steps=8`), `learning_rate=2e-4`, `optim="adamw_8bit"`,
      `weight_decay=0.01`, scheduler `linear`, warmup ≈ **5% de los pasos**, `seed=3407`.
- [ ] **Packing automático**: no forzar `packing=False`; dejar que Unsloth elija
      (packing / padding-free) o fijarlo con `PACKING=1|0` midiendo antes los pasos.
- [ ] **Longitud**: medir tokens reales con el tokenizer y fijar `MAX_LEN` justo por encima del
      p95 (por defecto **2048**). Descartar los ejemplos que no caben antes que cortar respuestas.
- [ ] **Plantilla Qwen3.5 una sola vez** al formatear, con `enable_thinking=True`; resultados de
      herramientas como rol `tool`; enmascarar prompts con `train_on_responses_only`
      (`<|im_start|>user\n` / `<|im_start|>assistant\n`) y **verificar que queden etiquetas**.
- [ ] **Datos**: mínimo 1.000 trayectorias nuevas únicas para entrenar (objetivo >1.000; Unsloth
      recomienda >1.000 filas para resultados óptimos). Mezcla 70% comunidad + 30% base curada y
      garantiza un **mínimo de 25% de ejemplos generales** (`PROPORCION_GENERAL_MIN=0.25`) que
      respondan sin herramientas. Para el entrenamiento manual se usa el seed **15k** (10.500
      nuevas + 4.500 base, ~30% general); para el semanal, replay acumulativo + colchón general.
      Si se preserva el razonamiento, mantener **≥75% de ejemplos con razonamiento**.
- [ ] **Tool calls solo con JSON válido** en el entrenamiento (sin ejemplos `invalid_json`): el
      parser del harness es estricto; una llamada mal formada es un fallo visible que se corrige
      en los datos, no con parches en el runtime.
- [ ] **Una sola GPU T4** para 0.8B (más rápido que repartir capas entre dos T4). Precisión
      automática (`bf16` en Ampere+, `fp16` en T4; `PRECISION=fp32` como escape ante NaN).
- [ ] **Exportar GGUF `q4_k_m`** (fallback `UD-Q4_K_XL`) y **probar el GGUF exportado** con el
      mismo chat template y EOS. Kitsune usa `llama.cpp` embebido + `Q4_K_M`.
- [ ] **Tokens y secretos** solo en Kaggle/GitHub/HF; nunca en el repositorio ni en logs.

---

## 1. Modelo y método de entrenamiento

| Aspecto | Decisión para Kitsune | Por qué (Unsloth) |
|---|---|---|
| Modelo base | `unsloth/Qwen3.5-0.8B` | Qwen3.5 Small (0.8B/2B/4B/9B): VLM unificado, 256K de contexto, 201 idiomas, híbrido con *thinking*. |
| Método | **LoRA 16-bit** (bf16 en Ampere+, fp16 en T4) | Unsloth: Qwen3.5 LoRA bf16 usa ~3 GB en 0.8B; QLoRA 4-bit tiene diferencias de cuantización mayores de lo normal y **no se recomienda** en Qwen3.5. |
| Full fine-tuning | No | Usa 4× más VRAM sin ventaja frente a LoRA bien ajustado. |
| LoRA `r` / `alpha` | 16 / 16 | Valores por defecto del notebook oficial Qwen3.5-0.8B. `alpha = r` o `2r`; subir `r` (32/64) solo si hay *underfitting* demostrado. |
| `target_modules` | 7 capas lineales (atención + MLP) | Unsloth: aplicar LoRA a todas las capas lineales principales es clave para igualar al FFT; ahorrar módulos apenas ahorra memoria y baja calidad. |
| `lora_dropout` | 0 | Optimizado por Unsloth; subir a 0.1 solo si hay sobreajuste. |
| `bias` | `"none"` | Menos parámetros y más rápido; sin ganancia práctica. |
| `use_rslora` / `loftq` | `False` / `None` | No hacen falta con `r=16`; LoftQ puede provocar picos de memoria al inicio. |
| Grad. checkpointing | `"unsloth"` | Reduce ~30% la VRAM y habilita contexto largo. |
| Semilla | `3407` | Reproducibilidad (mismo valor que los notebooks oficiales). |

---

## 2. Entorno, versiones e instalación

### 2.1 Versiones probadas (notebook oficial `Qwen3_5_(0_8B)_Vision.ipynb`)

| Paquete | Versión / rango | Motivo |
|---|---|---|
| `transformers` | `>=5.2,<6` (notebook: `5.2.0`) | **Qwen3.5 exige transformers v5**; v4 no funciona. |
| `trl` | `==0.22.2` | Versión del notebook oficial Qwen3.5. `SFTConfig`/`SFTTrainer` y `train_on_responses_only`. |
| `tokenizers` | `>=0.22.0,<=0.23.0` | Rango fijado por el notebook oficial. |
| `unsloth` / `unsloth_zoo` | última (`unsloth install-kernels`) | Parchea Qwen3.5 y compila kernels Triton (Mamba/atención/loss). |
| `torch` | `>=2.8` (notebook: `2.8.0`) | Necesario para kernels/compilación de Qwen3.5. |
| `torchao` | `>=0.16.0` | En PyTorch 2.11 usar `torchao==0.17.0`. |
| `bitsandbytes`, `sentencepiece`, `protobuf`, `gguf` | últimas | Optimizador 8-bit y exportación GGUF. |
| `pillow`, `torchvision` | últimas | Qwen3.5 es un VLM unificado (procesador multimodal); aunque entrenemos solo texto, algunas rutas los importan. |
| `sentence-transformers`, `huggingface_hub>=0.26` | últimas | Deduplicación semántica del pipeline y descarga/subida a HF. |
| `xformers` | opcional (best-effort en Kaggle) | Acelera las filas empaquetadas en T4 (8–21% según Unsloth); si no instala, Unsloth agrupa ejemplos de igual longitud. |

Instalación local recomendada (entorno CUDA):

```bash
pip install --upgrade --force-reinstall --no-cache-dir unsloth unsloth_zoo
# o directamente desde la lista fijada:
pip install -r brain-pipeline/requirements-train.txt
unsloth install-kernels
```

En Kaggle el kernel (`brain-pipeline/kaggle/kaggle_train.py`) instala el mismo conjunto con
`pip`, comprueba que `transformers` sea v5 (si no, fuerza la actualización) y ejecuta
`unsloth install-kernels` de forma best-effort antes de empezar.

> **Primeros pasos lentos = normal.** Qwen3.5 usa kernels Triton personalizados de Mamba; su
> compilación tarda más de lo habitual (especialmente en T4). La velocidad real se mide a partir
> del paso 3; no es un cuelgue.

### 2.2 Kernel de Kaggle

- `brain-pipeline/kaggle/kernel-metadata.json`: `is_private: true`, `enable_gpu: true`,
  `enable_internet: true`, `kernel_type: script`.
- El workflow `.github/workflows/autotrain.yml` lanza el kernel privado con
  `--accelerator NvidiaTeslaT4` (T4 x2). **Para 0.8B se usa una sola GPU**:
  `kaggle_train.py` fija `CUDA_VISIBLE_DEVICES=0` por defecto (evita repartir un modelo de
  ~1.6 GB entre dos GPUs, que añade latencia de comunicación). `KITSUNE_ALL_GPUS=1` deja todas
  visibles si algún día se amplía el modelo; `KITSUNE_CUDA_VISIBLE_DEVICES` permite elegir otra.
- El kernel descarga del dataset privado: `pipeline/scripts/*.py`, `base_curada*.jsonl`,
  `eval_set.jsonl`, `state/**`, `curated/**` (y `seed_10k.jsonl` solo en modo seed).
- **Nunca** subir tokens al repo: el workflow inyecta `HF_TOKEN` solo en la copia privada
  temporal del kernel.

---

## 3. Configuración de entrenamiento de Kitsune

### 3.1 Carga del modelo y LoRA (`2_entrenar.py`)

```python
model, tokenizer = FastLanguageModel.from_pretrained(
    model_name = "unsloth/Qwen3.5-0.8B",
    max_seq_length = MAX_LEN,              # 2048 por defecto (medido con el tokenizer)
    dtype = None,
    load_in_4bit = False,
    load_in_16bit = True,                  # LoRA 16-bit (recomendado por Unsloth para Qwen3.5)
    full_finetuning = False,
    use_gradient_checkpointing = "unsloth",
)

model = FastLanguageModel.get_peft_model(
    model,
    r = 16,
    lora_alpha = 16,
    lora_dropout = 0.0,
    bias = "none",
    use_rslora = False,
    loftq_config = None,
    target_modules = ["q_proj", "k_proj", "v_proj", "o_proj",
                      "gate_proj", "up_proj", "down_proj"],
    use_gradient_checkpointing = "unsloth",
    random_state = 3407,
)
```

- Se intenta `load_in_16bit=True` con `load_in_4bit=False`; si la firma de la versión instalada
  no acepta algún argumento, se reintenta sin él y finalmente con solo `load_in_4bit=False`.
- **No hay fallback silencioso a QLoRA 4-bit.** Si el 16-bit falla, el entrenamiento se detiene
  con un error claro. `QLORA=1` es solo una emergencia explícita y debe evitarse.
- `FastLanguageModel` es suficiente para SFT de solo texto (así lo indica la guía oficial de
  Qwen3.5). El notebook de visión usa `FastVisionModel` con `finetune_vision_layers=False` si
  algún día se quiere desactivar explícitamente la torre visual.

### 3.2 `SFTConfig` (`2_entrenar.py`)

```python
SFTConfig(
    dataset_text_field   = "text",
    max_seq_length       = MAX_LEN,          # 2048 (o 4096 si los datos lo piden)
    per_device_train_batch_size = 2,
    gradient_accumulation_steps = 8,         # batch efectivo = 16 (recomendado por Unsloth)
    num_train_epochs     = 1,                # 1–3 épocas como máximo; 1 para el flywheel
    learning_rate        = 2e-4,
    optim                = "adamw_8bit",
    weight_decay         = 0.01,
    lr_scheduler_type    = "linear",
    warmup_steps         = 5% de los pasos,  # p. ej. ~30 para 10.000 ejemplos / batch 16
    logging_steps        = 5,
    seed                 = 3407,
    bf16/fp16            = según GPU,        # ver 3.5
    dataset_num_proc     = 1,
    report_to            = "none",
    save_strategy        = "no",
    # packing: NO se fija a False; Unsloth decide automáticamente salvo PACKING=1|0
)
```

### 3.3 Variables de entorno del pipeline

| Variable | Defecto | Uso |
|---|---|---|
| `BASE_MODEL` | `unsloth/Qwen3.5-0.8B` | Base limpia; no cambiar por un modelo ya ajustado. |
| `MAX_LEN` | `2048` | Longitud máxima en tokens. Medir antes: el script registra p50/p95/máx y descarta los que no caben. |
| `MAX_THINK_CHARS` | `1200` | Recorte de bloques `<think>` en los datos (~300 tokens). |
| `BATCH_SIZE` / `GRAD_ACC` | `2` / `8` | Batch efectivo 16; si hay OOM, bajar batch y subir acumulación manteniendo el producto. |
| `EPOCAS` | `1` | No pasar de 3; el flywheel usa 1. |
| `LEARNING_RATE` | `2e-4` | Rango típico LoRA 2e-4–5e-6; si hay NaN tardío, probar 1e-4. |
| `WEIGHT_DECAY` | `0.01` | Regularización recomendada (0.01–0.1). |
| `WARMUP_STEPS` | auto (5% pasos) | Se calcula sobre `pasos_estimados`; override manual opcional. |
| `LORA_R` / `LORA_ALPHA` | `16` / `16` | Mantener `alpha ≥ r`; para `r≤8` usar alpha 16–32. |
| `LORA_DROPOUT` | `0.0` | Subir a 0.1 si hay sobreajuste. |
| `LORA_TARGETS` | 7 capas lineales | No recortar módulos salvo causa justificada. |
| `USE_RSLORA` | `0` | Solo para rangos altos si se necesita más estabilidad. |
| `PRECISION` | `auto` | `auto` = bf16 en Ampere+, fp16 en T4; `fp32` como escape ante NaN en T4/V100. |
| `PACKING` | `auto` | Sin definir = Unsloth elige; `1` fuerza packing; `0` lo desactiva. |
| `QLORA` | `0` | **No usar** en Qwen3.5; solo emergencia explícita. |
| `SEED` | `3407` | Reproducibilidad. |
| `GGUF_METHODS` | `q4_k_m,UD-Q4_K_XL` | Orden de intentos de exportación; el motor local exige `Q4_K_M`. |
| `NOMBRE_GGUF` | `Kitsune-0.8B-Q4_K_M.gguf` | Nombre estable que descargan los clientes. |
| `MIN_NUEVAS` | `1000` | Umbral semanal (Unsloth recomienda >1.000 filas). |
| `MAX_COMUNIDAD` | `7000` | Tope de comunidad en el replay acumulativo. |
| `PROPORCION_BASE` | `0.30` | 30% base curada para evitar *Model Collapse*. |
| `PROPORCION_GENERAL_MIN` | `0.25` | Mínimo de ejemplos generales (sin `<tool_call>`) en la mezcla final; se añaden desde la base si faltan. |
| `PERMITIR_SIN_GENERAL` | `0` | `1` desactiva el mínimo general (no recomendado; solo diagnóstico). |
| `MIN_NUEVAS` | `1000` | Umbral semanal (Unsloth recomienda >1.000 filas). |
| `MAX_PASOS` | `-1` | Solo pruebas de humo; en producción usar épocas. |
| `KITSUNE_ALL_GPUS` | `0` | `1` deja visibles todas las GPUs (por defecto solo GPU 0). |
| `KITSUNE_SEED_MODE` | `0` | `1` solo para la beta manual de 10k. |

### 3.4 Enmascarado de respuestas y verificación de etiquetas

- Se formatea cada trayectoria **una vez** con `tokenizer.apply_chat_template(..., tokenize=False,
  add_generation_prompt=False, enable_thinking=True)` (fallback sin `enable_thinking` y, en
  último caso, ChatML manual).
- Los resultados de herramientas llegan como mensajes `user` con prefijo
  `[Resultado de la herramienta \`...\`]`; al formatear se convierten a rol `tool` para que la
  plantilla Qwen3.5 los envuelva en `<tool_response>` y **conserve el `<think>` de todos los
  turnos** del bucle de herramientas. Si se dejaran como `user`, la plantilla interpretaría cada
  resultado como una consulta nueva y borraría el razonamiento anterior.
- Después de crear el `SFTTrainer` se aplica:

```python
trainer = train_on_responses_only(
    trainer,
    instruction_part = "<|im_start|>user\n",
    response_part    = "<|im_start|>assistant\n",
)
```

  Así solo se aprende de los turnos `assistant` (incluidos sus `<tool_call>`); system, user y
  tool response quedan en `-100`. Uso `train_on_responses_only` **o** `assistant_only_loss`, no
  ambos.
- **Verificación obligatoria** (`_verificar_mascara`): se inspecciona `labels` de la fila 0; si
  todos los tokens son `-100` se aborta con error claro (evita pérdida 0/NaN desde el paso 1) y
  se imprime una muestra de los tokens que aprende el modelo.

### 3.5 Precisión, packing y rendimiento

- **Precisión**: `auto` → bf16 si `torch.cuda.is_bf16_supported()` (Ampere+), fp16 en T4/Turing,
  fp32 en CPU. El notebook oficial Qwen3.5-0.8B corre en T4 con 16-bit LoRA. Si aparece NaN o
  pérdida inestable en T4/V100 (desbordamiento de fp16), relanzar con `PRECISION=fp32` (la beta
  de 10k ya entrenó en fp32 con éxito).
- **Packing**: Unsloth activa packing/padding-free automáticamente cuando se entrena por épocas
  en una GPU con dataset de texto no streaming; para `max_steps` o batches muy pequeños elige
  padding-free. Si se fuerza `PACKING=1`, las filas empaquetadas contienen más ejemplos y una
  época tiene menos pasos: revisa `pasos_estimados`/warmup. En T4 sin atención empaquetada rápida
  de PyTorch, conviene tener `xformers` instalado (el kernel lo instala best-effort; el notebook
  oficial lo incluye).
- **Una GPU**: 0.8B 16-bit LoRA ocupa ~3 GB; una T4 (16 GB) sobra. Repartir capas entre dos T4
  con `device_map` añade comunicación y no acelera el entrenamiento.
- **Primeros pasos**: la compilación de kernels de Qwen3.5 (Mamba Triton + `torch.compile`) hace
  que los pasos iniciales sean lentos; no juzgar la velocidad hasta el paso 3.
- **Recuperar memoria/velocidad**: Unsloth ya activa kernels fusionados, `adamw_8bit`, gradient
  checkpointing y compilación por capas. Para depurar: `UNSLOTH_ENABLE_LOGGING=1`,
  `UNSLOTH_MEMORY_REPORT=1`, `UNSLOTH_DEBUG_NONFINITE=1`.

---

## 4. Datos y plantilla Qwen3.5

### 4.1 Formato y composición

- Una trayectoria por línea: `{"messages":[{"role":"system"|"user"|"assistant"|"tool","content":"..."}]}`.
  El pipeline almacena los resultados de herramientas como `user` con `[Resultado de la
  herramienta \`...\`]`; `2_entrenar.py` los adapta a `tool` al formatear.
- Mezcla del flywheel: **70% nuevas únicas + 30% base curada** (`base_curada_4500.jsonl` o
  `base_curada_3k.jsonl`), deduplicadas por SHA-256 y similitud semántica > 0.85. Replay
  acumulativo semanal con tope `MAX_COMUNIDAD=7000` + base curada + colchón general hasta el
  **25%** de la mezcla final (`PROPORCION_GENERAL_MIN`).
- **Seed 15k manual** (recomendado para el reentrenamiento desde la base): 10.500 nuevas + 4.500
  base = 15.000 (~30% `general_chat`, ~70% trayectorias de herramientas con JSON válido), 1
  época, batch efectivo 16 ⇒ ~937 pasos estimados. Se genera con:
  `python brain-pipeline/scripts/generar_seed_10k.py --nuevas 10500 --base 4500`.
- **Reglas de composición**:
  - La familia `general_chat` cubre saludos, agradecimientos, despedidas, matemáticas,
    porcentajes, conversiones, álgebra, secuencias, traducción, definiciones, Rust/Cargo y
    conocimiento general; responde **sin `<tool_call>`**.
  - La familia `invalid_json` queda **fuera del entrenamiento**: con 0.8B el modelo imitaba las
    llamadas mal formadas. Todo `<tool_call>` de entrenamiento debe parsear como JSON estricto
    (`tool_calls_validos` en `2_entrenar.py` descarta lo contrario).
  - `2_entrenar.py` falla en claro si no hay suficientes ejemplos generales y no los puede
    rellenar desde la base (`PERMITIR_SIN_GENERAL=1` es solo diagnóstico).
- Umbral: **≥ 1.000 trayectorias nuevas únicas** para entrenar (Unsloth: mínimo razonable ~100
  filas, óptimo > 1.000; más datos de calidad suelen mejorar). Bajo el umbral se conserva el
  inbox y se acumula; `FORZAR_ENTRENAMIENTO=1` solo para mejoras críticas.
- **Evaluación**: `eval_set.jsonl` tiene **100 tareas de código + 36 generales** (incluye
  saludos/agradecimientos/despedidas). Una respuesta general solo puntúa si responde texto
  **sin tool calls**; `score_global = 0.75 · coding + 0.25 · general`. La beta 1.1.0 (entrenada
  solo con trayectorias de herramientas) regresó −16,7 pts en generales y se retiró; por eso el
  desequilibrio tool-only es ahora un error bloqueante.
- **Equilibrio**: la beta 1.1.0 regresó −16,7 pts en preguntas generales. Incluir respuestas
  directas/QA general en la base curada y evitar que el 100% de los datos sean trayectorias de
  herramientas. No repetir en exceso ejemplos pequeños (memorización).
- No reentrenar sobre el modelo ya ajustado: partir siempre de `unsloth/Qwen3.5-0.8B` y usar el
  historial `curated/**` como datos (evita deriva y olvido).

### 4.2 Razonamiento (*thinking*)

- Qwen3.5 Small (0.8B/2B/4B/9B) trae el **pensamiento desactivado por defecto en generación**;
  se activa con `enable_thinking=True` (en llama.cpp:
  `--chat-template-kwargs '{"enable_thinking":true}'`).
- En entrenamiento (`add_generation_prompt=False`) la plantilla Qwen3.5 emite
  `<|im_start|>assistant\n<think>\n...\n</think>\n\n{respuesta}` para los turnos `assistant`
  posteriores a la última consulta real cuando el contenido incluye `</think>`; si no incluye
  `<think>`, emite un bloque vacío `<think>\n\n</think>\n\n`. El script llama a
  `apply_chat_template(..., enable_thinking=True)` y acota cada bloque `<think>` a
  `MAX_THINK_CHARS=1200` (~300 tokens) para no inflar el contexto.
- Unsloth: si se quiere **preservar la capacidad de razonamiento**, mezclar ejemplos con
  razonamiento y respuestas directas manteniendo **como mínimo un 75% de ejemplos con
  razonamiento**; en caso contrario se puede entrenar sin razonamiento.
- El motor local de Kitsune activa el pensamiento con la plantilla y limita a 300 tokens el
  bloque antes de marcar `en_bucle`, por lo que los datos de entrenamiento deben respetar ese
  presupuesto.

### 4.3 Longitudes

- Medir **tokens reales** con el tokenizer de texto (`getattr(tokenizer, "tokenizer", tokenizer)`,
  porque Qwen3.5 puede devolver un procesador multimodal). El script imprime p50, p95, máximo y
  cuántos ejemplos superan `MAX_LEN`, y guarda `longitudes.json` + metadatos.
- Se **descartan** los ejemplos que superan `MAX_LEN` antes de entrenar (la respuesta va al final:
  truncar cortaría justo lo que se quiere aprender). Si se descarta más del 5%, el script avisa:
  subir `MAX_LEN` (p. ej. 4096) si esos ejemplos importan, o revisar los datos.
- Con los datos actuales (p95 ≈ 3.000 caracteres), `MAX_LEN=2048` es suficiente y es el valor que
  recomienda el notebook oficial como punto de partida.

### 4.4 Máscara correcta de la plantilla Qwen3.5

La plantilla de `unsloth/Qwen3.5-0.8B` emite:
- `user`: `<|im_start|>user\n{contenido}<|im_end|>\n`
- `tool`: `<|im_start|>user\n<tool_response>\n{contenido}\n</tool_response><|im_end|>\n`
- `assistant` posterior a la última consulta:
  `<|im_start|>assistant\n<think>\n{razonamiento}\n</think>\n\n{contenido}<|im_end|>\n`

Por eso los marcadores de `train_on_responses_only` son exactamente
`instruction_part="<|im_start|>user\n"` y `response_part="<|im_start|>assistant\n"`. El script
comprueba que la máscara deja tokens útiles antes de llamar a `trainer.train()`.

---

## 5. Exportación a GGUF y verificación

- `model.save_pretrained_gguf(dir, tokenizer, quantization_method="q4_k_m")` es el método oficial
  para `llama.cpp`/Ollama/Unsloth Studio. Kitsune prueba `q4_k_m` y, como fallback,
  `UD-Q4_K_XL`; guarda el GGUF mayor con el nombre canónico
  `Kitsune-0.8B-Q4_K_M.gguf` y conserva el `mmproj` de visión como
  `Kitsune-0.8B-Q4_K_M-mmproj-F16.gguf`.
- Antes de exportar se guarda el adaptador LoRA (`out/lora`) y el tokenizer; el `flywheel_meta.json`
  registra métricas, hashes y versiones del entorno.
- **Misma plantilla de chat y mismo EOS al inferir**: Unsloth señala que la causa más común de que
  un modelo funcione bien en Unsloth y mal tras exportar es usar otra plantilla o stop tokens.
  Kitsune usa la plantilla Qwen3.5 con `enable_thinking=true` en `local_engine.rs`.
- **Probar el GGUF exportado** con `llama.cpp` reciente y con el mismo prompt/plantilla que usa
  el harness (`construir_prompt`): un saludo debe responder texto sin `<tool_call>`, una tarea de
  código debe emitir una herramienta con JSON estricto, y una trayectoria con tool response debe
  conservar el formato `<tool_response>`.

```bash
llama-cli -m "/ruta/Kitsune-0.8B-Q4_K_M.gguf" \
  --conversation --single-turn --jinja \
  -p "¿Qué hace read_file? Responde en una frase." --temp 0 -n 64
```

- Nota Unsloth: los GGUF de Qwen3.5 (VLM con `mmproj` separado) **no funcionan en Ollama**; usar
  `llama.cpp`/`llama-server` o el `llama.cpp` embebido de Kitsune (`llama-cpp-2`). Para el
  cliente final, el archivo principal es el `Q4_K_M` (~533–547 MB) y el `mmproj` es opcional
  para texto.

### 5.1 Parámetros de inferencia recomendados (Unsloth, Qwen3.5 Small)

| Modo | Tarea | temp | top_p | top_k | min_p | presence_penalty |
|---|---|---|---|---|---|---|
| Thinking | General | 1.0 | 0.95 | 20 | 0.0 | 1.5 |
| Thinking | Código preciso (Kitsune) | 0.6 | 0.95 | 20 | 0.0 | 0.0 |
| Non-thinking | General | 0.7 | 0.8 | 20 | 0.0 | 1.5 |
| Non-thinking | Razonamiento | 1.0 | 0.95 | 20 | 0.0 | 1.5 |

`repeat_penalty` desactivado o 1.0; `presence_penalty` en 0.0–2.0 (valores altos pueden bajar
ligeramente el rendimiento). Contexto máximo 262.144 (extensible a 1M con YaRN); longitud de
salida adecuada hasta 32.768 tokens. El `local_engine.rs` de Kitsune usa
`temperature=0.6, top_p=0.95, top_k=20, min_p=0.0, presence_penalty=1.5` y pensamiento activado
con tope de 300 tokens.

---

## 6. Problemas típicos y solución

| Síntoma | Causa probable | Solución |
|---|---|---|
| Error al importar/cargar Qwen3.5 | `transformers` v4 | Instalar `transformers>=5.2,<6` (Qwen3.5 exige v5); verificar `transformers.__version__`. |
| OOM al cargar | VRAM insuficiente (no en T4 con 16-bit LoRA 0.8B) | `load_in_4bit=False` y `load_in_16bit=True`; no usar QLoRA en Qwen3.5; si hiciera falta, `offload_layers="auto"` o GPU mayor. |
| OOM en forward/backward | batch o `MAX_LEN` demasiado altos | Bajar `BATCH_SIZE` (1) y subir `GRAD_ACC` (16) manteniendo batch efectivo 16; reducir `MAX_LEN`; mantener gradient checkpointing `"unsloth"`. |
| OOM al guardar/exportar GGUF | merge + conversión en la misma sesión | Guardar LoRA primero; exportar/mergear en sesión limpia con `maximum_memory_usage=0.5` si hace falta. |
| Loss 0 o NaN desde el paso 1 | máscara de respuestas oculta todos los tokens / datos cortados | Revisar `_verificar_mascara` (no debe haber todo `-100`), plantilla y longitudes; no truncar respuestas. |
| NaN o pérdida creciente en T4/V100 | desbordamiento de fp16 | `PRECISION=fp32` (bf16/fp16 apagados); o bajar `LEARNING_RATE` a `1e-4`. |
| Pérdida baja (<0.2) y empeora en validación | sobreajuste | Menos épocas (1), `LORA_DROPOUT=0.1`, `WEIGHT_DECAY=0.1`, ampliar/equilibrar datos, o escalar `lora_alpha` a la mitad al inferir. |
| Pérdida estancada / *underfitting* | `alpha` bajo, época insuficiente, datos poco relevantes | `lora_alpha >= r` (16–32), subir rango (32), más épocas (≤3), datos de mayor calidad; probar lr 2e-4 vs 1e-4. |
| Muy lento al inicio | compilar kernels Mamba Triton de Qwen3.5 | Normal en los primeros pasos (más en T4); medir desde el paso 3; no desactivar compilación salvo diagnóstico (`UNSLOTH_BLOCK_COMPILE=0`). |
| Lento de forma sostenida | batch pequeño / padding / recompilación | Packing automático (dejar `PACKING` sin definir o `1`), xformers en T4, `UNSLOTH_ENABLE_LOGGING=1` para ver recompilaciones. |
| El GGUF exportado responde peor o entra en bucle | plantilla de chat / EOS distintos al entrenar | Usar exactamente la plantilla Qwen3.5 y EOS de entrenamiento; probar con `llama-cli --jinja --conversation`; no usar Ollama con estos GGUF. |
| `torchao` incompatible | PyTorch 2.11 con torchao viejo | `pip install --no-deps --upgrade "torchao>=0.16.0"` (en PyTorch 2.11, `torchao==0.17.0`). |
| El kernel de Kaggle no entrena | <1.000 nuevas o error de secreto | Es lo esperado bajo el umbral (el inbox se conserva); revisar logs de `kaggle_train.py` y secreto `HF_TOKEN`. |

Variables útiles de diagnóstico (definir antes de importar Unsloth):

```bash
UNSLOTH_ENABLE_LOGGING=1      # qué speedups se activaron y por qué no
UNSLOTH_MEMORY_REPORT=1       # VRAM en el primer forward y primer paso de optimizador
UNSLOTH_DEBUG_NONFINITE=1     # primera capa con NaN/Inf
UNSLOTH_COMPILE_DISABLE=1     # diagnóstico de problemas de compilación (más lento)
```

---

## 7. Archivos que implementan esta guía

| Archivo | Responsabilidad |
|---|---|
| `brain-pipeline/scripts/2_entrenar.py` | Mezcla 70/30, limpieza de `<think>`, formateo con plantilla Qwen3.5, medición de longitudes, LoRA 16-bit, `SFTConfig`, máscara + verificación, evaluación antes/después y exportación GGUF. |
| `brain-pipeline/kaggle/kaggle_train.py` | Runner de Kaggle: instala versiones correctas (`transformers` v5, `trl==0.22.2`, tokenizers, torchao), `unsloth install-kernels`, fija una GPU T4, descarga dataset/estado, deduplica, aplica umbral/replay, entrena, publica y archiva. |
| `brain-pipeline/requirements-train.txt` | Dependencias de entrenamiento fijadas para local/WSL. |
| `brain-pipeline/kaggle/kernel-metadata.json` | Kernel privado con GPU e Internet. |
| `.github/workflows/autotrain.yml` | Lanzamiento semanal (domingos 03:00 UTC) con `--accelerator NvidiaTeslaT4`, umbral `MIN_NUEVAS`, `FORZAR_ENTRENAMIENTO` desde `workflow_dispatch`. |
| `crates/kitsune-desktop/src/ai/local_engine.rs` | Inferencia embebida `llama.cpp` + GGUF `Q4_K_M`, plantilla Qwen3.5 con pensamiento y anti-bucle. |

---

## 8. Errores que NO se deben cometer

1. Usar QLoRA 4-bit en Qwen3.5 "porque ahorra VRAM" (0.8B no lo necesita y Unsloth lo desaconseja).
2. Instalar `transformers<5` o dejar que pip lo degrade (Qwen3.5 no carga).
3. Entrenar desde el modelo ya afinado en vez de la base limpia (deriva/olvido).
4. Fijar `packing=False` sin medir, o activar `PACKING=1` sin recalcular pasos/warmup.
5. No medir tokens y truncar trayectorias (se corta la respuesta que se quiere aprender).
6. Quitar `train_on_responses_only` o no verificar las etiquetas (se entrena el prompt o no se
   aprende nada).
7. Cambiar la plantilla de chat o el EOS al exportar/inferir.
8. Entrenar con menos de 1.000 filas nuevas sin `FORZAR_ENTRENAMIENTO=1`.
9. Poner tokens, cuentas o secretos en el repositorio o en logs.
10. Evaluar solo con tareas de herramientas: incluir siempre preguntas generales para detectar
    regresiones como la de la beta 1.1.0.
11. Añadir parches en el harness (`fast-path` social, bloqueo de herramientas, reparación de
    JSON) para tapar un modelo roto: el harness debe reflejar fielmente lo que hace el modelo;
    los fallos se corrigen en los datos y en el reentrenamiento.
12. Entrenar con tool_calls de JSON inválido o con una mezcla sin ejemplos generales.

---

## Reset y entrenamiento manual 15k (procedimiento)

1. **Regenerar datos** (determinista):
   ```bash
   python brain-pipeline/scripts/generar_seed_10k.py --nuevas 10500 --base 4500
   ```
   Produce `seed_15k.jsonl`, `base_curada_4500.jsonl`, `eval_set.jsonl` (100 código + 36
   generales) y `seed_manifest.json`.
2. **Subir al dataset privado de HF**: `seed_15k.jsonl`, `base_curada_4500.jsonl`,
   `seed_10k.jsonl`, `base_curada_3k.jsonl`, `base_curada.jsonl`, `eval_set.jsonl`,
   `seed_manifest.json`, `pipeline/scripts/*.py`; reemplazar `curated/seed_10k.jsonl` por el
   nuevo seed (o vaciar `curated/`) y fijar `state/version.json` en `{"version":"1.0.0"}`.
3. **Lanzar kernel manual** con `KITSUNE_SEED_MODE=1`, `BASE_MODEL=unsloth/Qwen3.5-0.8B`,
   `HF_DATASET_REPO` y `HF_MODEL_REPO` reales, `HF_TOKEN` inyectado solo en la copia privada y
   acelerador `NvidiaTeslaT4`. El kernel detecta `seed_15k.jsonl` + `base_curada_4500.jsonl`.
4. Tras publicar y superar la evaluación, el repo comunitario
   `recargarcod1/Kitsune-0.8B-GGUF` vuelve a ser el modelo por defecto del cliente (con
   auto-actualización); la base limpia queda como fallback o con
   `KITSUNE_MODEL_REPO=unsloth/Qwen3.5-0.8B-GGUF`. El flywheel semanal sigue solo con
   `MIN_NUEVAS=1000`, `PROPORCION_GENERAL_MIN=0.25` y replay acumulativo.

### Resultado real del reentrenamiento 15k (26/12/2026)

- **Modelo publicado:** `1.1.0` en `recargarcod1/Kitsune-0.8B-GGUF`
  (`Kitsune-0.8B-Q4_K_M.gguf`, sha256 `1b806be117214de44f5396a1d84ed713d4900372932b85b4955f496a5a843b7f`,
  547.314.272 bytes + `mmproj`).
- **Entrenamiento:** 15.000 ejemplos (10.500 nuevas + 4.500 base; 4.495 generales = 29,97%),
  1 época, LoRA 16-bit (r=16, alpha=16, 7 módulos), fp16 en T4, batch efectivo 16, máscara de
  respuestas verificada, longitudes máx. 1029 tokens (`max_len=2048`).
- **Evaluación (136 tareas):** `score_global` 0.2301 → **0.8614** (+63,1 pts);
  `tool_call_rate`, `json_valido_rate`, `primer_tool_ok_rate`, `args_ok_rate` y `think_ok_rate`
  **100%**; `verificacion_rate` 20%; `general_ok_rate` 88,9% → 80,6%;
  `general_sin_tools_rate` **100%** (sin herramientas ante saludos/preguntas generales).
- **Lección:** mezclar ~30% `general_chat` + ~70% trayectorias con JSON estricto corrigió la
  regresión tool-only del `1.1.0` anterior. La puerta de calidad de `3_publicar.py`
  (`EVAL_MIN_DELTA=0.0`, `EVAL_MIN_GENERAL_SIN_TOOLS=0.85`) bloquea futuras regresiones.

## 9. Fuentes oficiales de Unsloth

- Qwen3.5 Fine-tuning Guide: <https://unsloth.ai/docs/models/qwen3.5/fine-tune>
- Qwen3.5 — How to Run Locally (hardware, plantilla, thinking, parámetros): <https://unsloth.ai/docs/models/qwen3.5>
- Notebook oficial Qwen3.5-0.8B Vision: <https://colab.research.google.com/github/unslothai/notebooks/blob/main/nb/Qwen3_5_\(0_8B\)_Vision.ipynb>
  (crudo: <https://raw.githubusercontent.com/unslothai/notebooks/main/nb/Qwen3_5_(0_8B)_Vision.ipynb>)
- Fine-tuning LLMs Guide: <https://unsloth.ai/docs/get-started/fine-tuning-llms-guide>
- LoRA Hyperparameters Guide: <https://unsloth.ai/docs/get-started/fine-tuning-llms-guide/lora-hyperparameters-guide>
- Training Settings & Environment Variables: <https://unsloth.ai/docs/get-started/fine-tuning-llms-guide/training-settings>
- Prepare a Dataset (longitudes, split, máscara de respuestas): <https://unsloth.ai/docs/get-started/fine-tuning-llms-guide/datasets-guide/prepare-a-dataset>
- Datasets Guide (tamaño recomendado, formatos): <https://unsloth.ai/docs/get-started/fine-tuning-llms-guide/datasets-guide>
- Faster Fine-tuning (packing, padding-free, CUDA graphs): <https://unsloth.ai/docs/get-started/fine-tuning-llms-guide/faster-fine-tuning>
- Troubleshooting (OOM, NaN, lentitud): <https://unsloth.ai/docs/basics/troubleshooting-and-faqs/troubleshooting>
- Saving to GGUF: <https://unsloth.ai/docs/basics/inference-and-deployment/saving-to-gguf>
- Índice completo de documentación: <https://unsloth.ai/docs/llms.txt>

---

## 10. Registro de cambios

### Reset a la base 1.0.0 + entrenamiento 15k (2026-12-25)

- **Harness limpio**: se eliminaron el fast-path social (`es_social_simple`,
  `respuesta_social_fallback`), la instrucción prioritaria para saludos, el bloqueo de
  herramientas en `ToolTagExtractor` y la reparación permisiva `reparar_json_tool`. El parser de
  `<tool_call>` vuelve a exigir JSON estricto y el prompt vuelve a ser el formato de entrenamiento.
- **Modelo base por defecto**: `Kitsune 1.0.0-0.8B` = Qwen3.5-0.8B sin tocar
  (`unsloth/Qwen3.5-0.8B-GGUF`). El repo comunitario queda opt-in con `KITSUNE_MODEL_REPO`
  mientras se reentrena; el `1.1.0` tool-only se retiró del repo público.
- **Datos equilibrados**: `generar_seed_10k.py` añade la familia `general_chat`, elimina
  `invalid_json` del entrenamiento y soporta el seed **15k** (`seed_15k.jsonl` +
  `base_curada_4500.jsonl`); `eval_set.jsonl` pasa a **136 tareas** (100 código + 36 generales).
- **Mezcla protegida**: `PROPORCION_GENERAL_MIN=0.25` y `tool_calls_validos` en
  `2_entrenar.py`; el entrenamiento falla si la mezcla queda tool-only.
- **Evaluación**: las preguntas generales exigen respuesta en texto sin tool calls y pesan 25%
  del `score_global` (`general_sin_tools_rate` visible en el reporte).
- **Kernel**: detecta automáticamente `seed_15k.jsonl` + `base_curada_4500.jsonl` en modo seed
  (fallback 10k), y usa `base_curada_4500` > `base_curada_3k` > `base_curada.jsonl` en semanal.

### Revisión Unsloth inicial (2026-12-25)

- Se fijó `transformers>=5.2,<6`, `trl==0.22.2`, `tokenizers 0.22–0.23`, `torchao>=0.16.0`,
  `torchvision`/`pillow` y `unsloth install-kernels` en el kernel y en `requirements-train.txt`.
- `2_entrenar.py`: se eliminó el fallback silencioso a QLoRA 4-bit (`QLORA=1` solo explícito);
  se añadió `bias="none"`, `use_rslora`, `loftq_config`, `use_gradient_checkpointing="unsloth"`
  al cargar; warmup automático al 5%; `dataset_num_proc=1`; packing automático de Unsloth;
  `PRECISION=auto|bf16|fp16|fp32`; medición de longitudes con descarte de ejemplos que no caben;
  verificación de la máscara de etiquetas; metadatos ampliados (precisión, LoRA, versiones).
- `MAX_LEN` por defecto pasa a `2048` (medido; override `MAX_LEN` para subir).
- `kaggle_train.py`: instalación verificada de transformers v5, kernels de Unsloth y una sola GPU
  T4 por defecto (`CUDA_VISIBLE_DEVICES=0`, override `KITSUNE_ALL_GPUS=1`); configuración común
  de entrenamiento centralizada y ampliable por variables de entorno.
