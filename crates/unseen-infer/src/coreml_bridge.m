#import <CoreML/CoreML.h>
#import <Foundation/Foundation.h>
#include <limits.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define UNSEEN_COREML_MAX_RANK 8

typedef struct UnseenCoreMlHandle {
  void *model;          // CFBridgingRetain(MLModel *)
  void *input_name;     // CFBridgingRetain(NSString *)
  char *temp_compiled;  // Optional temporary .mlmodelc to delete on free
} UnseenCoreMlHandle;

typedef struct UnseenCoreMlTensorOut {
  float *data;
  size_t len;
  int64_t shape[UNSEEN_COREML_MAX_RANK];
  size_t rank;
} UnseenCoreMlTensorOut;

static void set_error(char **err_out, NSString *msg) {
  if (!err_out) return;
  const char *utf8 = msg ? [msg UTF8String] : "unknown CoreML error";
  *err_out = strdup(utf8 ? utf8 : "unknown CoreML error");
}

static char *dup_nsstring(NSString *s) {
  if (!s) return NULL;
  const char *utf8 = [s UTF8String];
  return utf8 ? strdup(utf8) : NULL;
}

static void remove_temp_path(char *temp_path) {
  if (!temp_path) return;
  NSString *p = [NSString stringWithUTF8String:temp_path];
  if (p) {
    [[NSFileManager defaultManager] removeItemAtPath:p error:nil];
  }
  free(temp_path);
}

void unseen_coreml_free_string(char *s) {
  free(s);
}

void unseen_coreml_free_outputs(UnseenCoreMlTensorOut *outs, size_t count) {
  if (!outs) return;
  for (size_t i = 0; i < count; i++) {
    free(outs[i].data);
    outs[i].data = NULL;
    outs[i].len = 0;
    outs[i].rank = 0;
  }
}

void unseen_coreml_free(UnseenCoreMlHandle *h) {
  if (!h) return;
  @autoreleasepool {
    if (h->model) {
      CFBridgingRelease(h->model);
      h->model = NULL;
    }
    if (h->input_name) {
      CFBridgingRelease(h->input_name);
      h->input_name = NULL;
    }
    if (h->temp_compiled) {
      remove_temp_path(h->temp_compiled);
      h->temp_compiled = NULL;
    }
  }
  free(h);
}

static MLModel *compile_and_load_package(
    NSURL *sourceURL,
    NSURL *targetCacheURL,
    MLModelConfiguration *cfg,
    char **temp_out,
    NSError **err_out) {
  NSFileManager *fm = [NSFileManager defaultManager];
  NSURL *compiled = [MLModel compileModelAtURL:sourceURL error:err_out];
  if (!compiled) {
    return nil;
  }

  NSURL *loadURL = compiled;
  if (targetCacheURL) {
    NSString *parent = [targetCacheURL.path stringByDeletingLastPathComponent];
    [fm createDirectoryAtPath:parent withIntermediateDirectories:YES attributes:nil error:nil];
    // Stage into the cache directory's own filesystem first so the final move
    // to targetCacheURL is an atomic same-volume rename.
    NSString *stageName = [NSString stringWithFormat:@".stage-%@.mlmodelc", [NSUUID UUID].UUIDString];
    NSURL *stageURL = [[NSURL fileURLWithPath:parent] URLByAppendingPathComponent:stageName];
    if ([fm copyItemAtURL:compiled toURL:stageURL error:nil]) {
      [fm removeItemAtURL:compiled error:nil];
      if ([fm moveItemAtURL:stageURL toURL:targetCacheURL error:nil]) {
        loadURL = targetCacheURL;
      } else if ([fm fileExistsAtPath:targetCacheURL.path]) {
        // Another concurrent load won the race.
        [fm removeItemAtURL:stageURL error:nil];
        loadURL = targetCacheURL;
      } else {
        loadURL = stageURL;
        *temp_out = dup_nsstring(stageURL.path);
      }
    } else {
      loadURL = compiled;
      *temp_out = dup_nsstring(compiled.path);
    }
  } else {
    *temp_out = dup_nsstring(compiled.path);
  }

  MLModel *model = [MLModel modelWithContentsOfURL:loadURL configuration:cfg error:err_out];
  if (!model && *temp_out) {
    remove_temp_path(*temp_out);
    *temp_out = NULL;
  }
  return model;
}

// compute_mode: 0 = CPUAndGPU, 1 = All (ANE+GPU+CPU), 2 = CPUOnly.
UnseenCoreMlHandle *unseen_coreml_load(
    const char *model_path,
    int compute_mode,
    const char *cache_path,
    const char *const *output_names,
    size_t num_outputs,
    char **err_out) {
  if (err_out) *err_out = NULL;
  if (!model_path || model_path[0] == '\0') {
    set_error(err_out, @"empty CoreML model path");
    return NULL;
  }
  if (num_outputs > 0 && !output_names) {
    set_error(err_out, @"missing output_names array");
    return NULL;
  }
  @autoreleasepool {
    @try {
      NSString *path = [NSString stringWithUTF8String:model_path];
      if (!path) {
        set_error(err_out, @"invalid UTF-8 CoreML model path");
        return NULL;
      }
      NSFileManager *fm = [NSFileManager defaultManager];
      if (![fm fileExistsAtPath:path]) {
        set_error(err_out, [NSString stringWithFormat:@"CoreML model not found at %@", path]);
        return NULL;
      }

      MLModelConfiguration *cfg = [[MLModelConfiguration alloc] init];
      if (compute_mode == 1) {
        cfg.computeUnits = MLComputeUnitsAll;
      } else if (compute_mode == 2) {
        cfg.computeUnits = MLComputeUnitsCPUOnly;
      } else {
        cfg.computeUnits = MLComputeUnitsCPUAndGPU;
      }

      NSURL *sourceURL = [NSURL fileURLWithPath:path];
      char *tempCompiled = NULL;
      NSError *err = nil;
      MLModel *model = nil;

      NSString *ext = path.pathExtension.lowercaseString;
      if ([ext isEqualToString:@"mlpackage"] || [ext isEqualToString:@"mlmodel"]) {
        NSURL *targetCacheURL = nil;
        if (cache_path && cache_path[0] != '\0') {
          NSString *cacheStr = [NSString stringWithUTF8String:cache_path];
          if (cacheStr) {
            targetCacheURL = [NSURL fileURLWithPath:cacheStr];
          }
        }
        // Try existing cached .mlmodelc first; if corrupt or OS-incompatible,
        // purge and fall back to compiling from the original sourceURL.
        if (targetCacheURL && [fm fileExistsAtPath:targetCacheURL.path]) {
          model = [MLModel modelWithContentsOfURL:targetCacheURL configuration:cfg error:&err];
          if (!model) {
            [fm removeItemAtURL:targetCacheURL error:nil];
            err = nil;
          }
        }
        if (!model) {
          model = compile_and_load_package(sourceURL, targetCacheURL, cfg, &tempCompiled, &err);
        }
      } else {
        model = [MLModel modelWithContentsOfURL:sourceURL configuration:cfg error:&err];
      }

      if (!model) {
        remove_temp_path(tempCompiled);
        set_error(err_out, err ? err.localizedDescription : @"MLModel load failed");
        return NULL;
      }

      NSDictionary<NSString *, MLFeatureDescription *> *inputs = model.modelDescription.inputDescriptionsByName;
      NSString *inputName = nil;
      if (inputs[@"image"]) {
        inputName = @"image";
      } else if (inputs.count == 1) {
        inputName = inputs.allKeys.firstObject;
      } else {
        remove_temp_path(tempCompiled);
        set_error(
            err_out,
            [NSString stringWithFormat:@"CoreML model has %lu inputs and none is named 'image'",
                                       (unsigned long)inputs.count]);
        return NULL;
      }

      // Eagerly verify expected output features so invalid imports fail at load time.
      NSDictionary<NSString *, MLFeatureDescription *> *outputs = model.modelDescription.outputDescriptionsByName;
      for (size_t i = 0; i < num_outputs; i++) {
        NSString *name = output_names[i] ? [NSString stringWithUTF8String:output_names[i]] : nil;
        if (!name) {
          remove_temp_path(tempCompiled);
          set_error(err_out, @"invalid UTF-8 expected CoreML output name");
          return NULL;
        }
        MLFeatureDescription *desc = outputs[name];
        if (!desc || desc.type != MLFeatureTypeMultiArray) {
          remove_temp_path(tempCompiled);
          set_error(
              err_out,
              [NSString stringWithFormat:@"CoreML model missing MultiArray output '%@'", name]);
          return NULL;
        }
      }

      UnseenCoreMlHandle *h = (UnseenCoreMlHandle *)calloc(1, sizeof(UnseenCoreMlHandle));
      if (!h) {
        remove_temp_path(tempCompiled);
        set_error(err_out, @"out of memory allocating CoreML handle");
        return NULL;
      }
      h->model = (void *)CFBridgingRetain(model);
      h->input_name = (void *)CFBridgingRetain(inputName);
      h->temp_compiled = tempCompiled;
      return h;
    } @catch (NSException *ex) {
      set_error(err_out, [NSString stringWithFormat:@"CoreML exception (%@): %@", ex.name, ex.reason]);
      return NULL;
    }
  }
}

static int copy_bytes_to_f32(
    const void *bytes,
    size_t byte_len,
    int is_fp16,
    int contiguous,
    size_t rank,
    const size_t *dims,
    const size_t *st,
    size_t total,
    float *buf,
    char **err_out) {
  size_t elem_bytes = is_fp16 ? sizeof(__fp16) : sizeof(float);
  size_t max_elems = byte_len / elem_bytes;

  if (contiguous) {
    if (total > max_elems) {
      set_error(err_out, @"CoreML output buffer shorter than shape");
      return -1;
    }
    if (!is_fp16) {
      memcpy(buf, bytes, total * sizeof(float));
    } else {
      const __fp16 *src16 = (const __fp16 *)bytes;
      for (size_t i = 0; i < total; i++) {
        buf[i] = (float)src16[i];
      }
    }
    return 0;
  }

  // Validate maximum reachable element offset up front with overflow checks so
  // the inner copy loop is guaranteed in-bounds and UB-free.
  size_t max_off = 0;
  for (size_t d = 0; d < rank; d++) {
    size_t step_span = 0;
    if (__builtin_mul_overflow(dims[d] - 1, st[d], &step_span) ||
        __builtin_add_overflow(max_off, step_span, &max_off)) {
      set_error(err_out, @"CoreML strided output offset overflow");
      return -1;
    }
  }
  if (max_off >= max_elems) {
    set_error(err_out, @"CoreML strided output exceeds backing buffer");
    return -1;
  }

  const float *src32 = (const float *)bytes;
  const __fp16 *src16 = (const __fp16 *)bytes;
  // Fast inner-row path when the innermost dimension is unit-strided (common
  // for Metal row-padded MLMultiArrays).
  size_t inner = dims[rank - 1];
  if (st[rank - 1] == 1 && rank > 1) {
    size_t outer_total = total / inner;
    size_t idx[UNSEEN_COREML_MAX_RANK] = {0};
    size_t base_off = 0;
    for (size_t row = 0; row < outer_total; row++) {
      float *dst_row = buf + row * inner;
      if (!is_fp16) {
        memcpy(dst_row, src32 + base_off, inner * sizeof(float));
      } else {
        const __fp16 *s = src16 + base_off;
        for (size_t j = 0; j < inner; j++) {
          dst_row[j] = (float)s[j];
        }
      }
      if (row + 1 < outer_total) {
        for (size_t d = rank - 1; d-- > 0;) {
          idx[d]++;
          base_off += st[d];
          if (idx[d] < dims[d]) break;
          base_off -= idx[d] * st[d];
          idx[d] = 0;
        }
      }
    }
    return 0;
  }

  size_t idx[UNSEEN_COREML_MAX_RANK] = {0};
  size_t off = 0;
  for (size_t i = 0; i < total; i++) {
    buf[i] = is_fp16 ? (float)src16[off] : src32[off];
    if (i + 1 < total) {
      for (size_t d = rank; d-- > 0;) {
        idx[d]++;
        off += st[d];
        if (idx[d] < dims[d]) break;
        off -= idx[d] * st[d];
        idx[d] = 0;
      }
    }
  }
  return 0;
}

static int copy_multiarray_to_f32(
    MLMultiArray *arr,
    UnseenCoreMlTensorOut *dst,
    char **err_out) {
  NSArray<NSNumber *> *shape = arr.shape;
  NSArray<NSNumber *> *strides = arr.strides;
  NSUInteger rank = shape.count;
  if (rank == 0 || rank > UNSEEN_COREML_MAX_RANK || strides.count != rank) {
    set_error(err_out, [NSString stringWithFormat:@"unsupported CoreML output rank %lu", (unsigned long)rank]);
    return -1;
  }

  size_t max_total = SIZE_MAX / sizeof(float);
  if (max_total > (size_t)PTRDIFF_MAX) {
    max_total = (size_t)PTRDIFF_MAX;
  }

  size_t total = 1;
  size_t dims[UNSEEN_COREML_MAX_RANK] = {0};
  size_t st[UNSEEN_COREML_MAX_RANK] = {0};
  for (NSUInteger d = 0; d < rank; d++) {
    int64_t dim = shape[d].longLongValue;
    int64_t stride = strides[d].longLongValue;
    if (dim <= 0 || stride < 0) {
      set_error(err_out, @"invalid CoreML output shape or stride");
      return -1;
    }
    size_t udim = (size_t)dim;
    if (udim > max_total / total) {
      set_error(err_out, @"CoreML output element count overflow");
      return -1;
    }
    dims[d] = udim;
    st[d] = (size_t)stride;
    total *= udim;
  }

  MLMultiArrayDataType dtype = arr.dataType;
  int is_fp16 = 0;
  if (dtype == MLMultiArrayDataTypeFloat32) {
    is_fp16 = 0;
  } else {
    int matched_fp16 = 0;
    if (@available(macOS 12.0, iOS 16.0, *)) {
      if (dtype == MLMultiArrayDataTypeFloat16) {
        matched_fp16 = 1;
      }
    }
    if (!matched_fp16) {
      set_error(err_out, [NSString stringWithFormat:@"unsupported CoreML output dtype %ld", (long)dtype]);
      return -1;
    }
    is_fp16 = 1;
  }

  int contiguous = 1;
  size_t expected_stride = 1;
  for (size_t d = (size_t)rank; d-- > 0;) {
    if (dims[d] > 1 && st[d] != expected_stride) {
      contiguous = 0;
      break;
    }
    if (__builtin_mul_overflow(expected_stride, dims[d], &expected_stride)) {
      contiguous = 0;
      break;
    }
  }

  float *buf = (float *)malloc(total * sizeof(float));
  if (!buf) {
    set_error(err_out, @"out of memory allocating CoreML output tensor");
    return -1;
  }

  __block int status = -1;
  const size_t *dims_ptr = dims;
  const size_t *st_ptr = st;
  if (@available(macOS 12.3, iOS 15.4, *)) {
    [arr getBytesWithHandler:^(const void *bytes, NSInteger size) {
      if (!bytes || size < 0) {
        set_error(err_out, @"CoreML output buffer unavailable");
        status = -1;
        return;
      }
      status = copy_bytes_to_f32(
          bytes, (size_t)size, is_fp16, contiguous, (size_t)rank, dims_ptr, st_ptr, total, buf, err_out);
    }];
  } else {
    size_t elem_bytes = is_fp16 ? sizeof(__fp16) : sizeof(float);
    size_t byte_len = (size_t)arr.count * elem_bytes;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    const void *bytes = arr.dataPointer;
#pragma clang diagnostic pop
    if (!bytes) {
      set_error(err_out, @"CoreML output buffer unavailable");
      status = -1;
    } else {
      status = copy_bytes_to_f32(
          bytes, byte_len, is_fp16, contiguous, (size_t)rank, dims_ptr, st_ptr, total, buf, err_out);
    }
  }

  if (status != 0) {
    free(buf);
    return -1;
  }

  dst->data = buf;
  dst->len = total;
  dst->rank = (size_t)rank;
  for (NSUInteger d = 0; d < rank; d++) {
    dst->shape[d] = (int64_t)dims[d];
  }
  return 0;
}

int unseen_coreml_run(
    UnseenCoreMlHandle *h,
    const float *input_data,
    size_t input_len,
    const int64_t *input_shape,
    size_t input_rank,
    const char *const *output_names,
    size_t num_outputs,
    UnseenCoreMlTensorOut *outputs_out,
    char **err_out) {
  if (err_out) *err_out = NULL;
  if (!h || !h->model || !h->input_name || !input_data || !input_shape || !output_names || !outputs_out) {
    set_error(err_out, @"invalid arguments to unseen_coreml_run");
    return -1;
  }
  if (input_rank == 0 || input_rank > UNSEEN_COREML_MAX_RANK) {
    set_error(err_out, @"unsupported CoreML input rank");
    return -1;
  }
  memset(outputs_out, 0, num_outputs * sizeof(UnseenCoreMlTensorOut));

  @autoreleasepool {
    @try {
      MLModel *model = (__bridge MLModel *)h->model;
      NSString *inputName = (__bridge NSString *)h->input_name;

      int64_t rowStrides[UNSEEN_COREML_MAX_RANK] = {0};
      size_t elemCount = 1;
      for (size_t d = input_rank; d-- > 0;) {
        if (input_shape[d] <= 0) {
          set_error(err_out, @"non-positive CoreML input dimension");
          return -1;
        }
        if (elemCount > (size_t)INT64_MAX) {
          set_error(err_out, @"CoreML input stride overflow");
          return -1;
        }
        rowStrides[d] = (int64_t)elemCount;
        if (__builtin_mul_overflow(elemCount, (size_t)input_shape[d], &elemCount)) {
          set_error(err_out, @"CoreML input shape overflow");
          return -1;
        }
      }
      if (elemCount != input_len) {
        set_error(err_out, @"CoreML input buffer length does not match shape");
        return -1;
      }

      NSMutableArray<NSNumber *> *shapeArr = [NSMutableArray arrayWithCapacity:input_rank];
      NSMutableArray<NSNumber *> *strideArr = [NSMutableArray arrayWithCapacity:input_rank];
      for (size_t d = 0; d < input_rank; d++) {
        [shapeArr addObject:@(input_shape[d])];
        [strideArr addObject:@(rowStrides[d])];
      }

      NSError *err = nil;
      MLMultiArray *inArr = [[MLMultiArray alloc] initWithDataPointer:(void *)input_data
                                                                shape:shapeArr
                                                             dataType:MLMultiArrayDataTypeFloat32
                                                              strides:strideArr
                                                          deallocator:nil
                                                                error:&err];
      if (!inArr) {
        set_error(err_out, err ? err.localizedDescription : @"failed to wrap input MLMultiArray");
        return -1;
      }

      MLDictionaryFeatureProvider *provider = [[MLDictionaryFeatureProvider alloc]
          initWithDictionary:@{inputName: [MLFeatureValue featureValueWithMultiArray:inArr]}
                       error:&err];
      if (!provider) {
        set_error(err_out, err ? err.localizedDescription : @"failed to build MLFeatureProvider");
        return -1;
      }

      id<MLFeatureProvider> res = [model predictionFromFeatures:provider error:&err];
      if (!res) {
        set_error(err_out, err ? err.localizedDescription : @"CoreML prediction failed");
        return -1;
      }

      for (size_t i = 0; i < num_outputs; i++) {
        NSString *name = output_names[i] ? [NSString stringWithUTF8String:output_names[i]] : nil;
        if (!name) {
          unseen_coreml_free_outputs(outputs_out, i);
          set_error(err_out, @"invalid UTF-8 CoreML output name");
          return -1;
        }
        MLFeatureValue *val = [res featureValueForName:name];
        MLMultiArray *outArr = val.multiArrayValue;
        if (!outArr) {
          unseen_coreml_free_outputs(outputs_out, i);
          set_error(err_out, [NSString stringWithFormat:@"CoreML output '%@' missing or not MLMultiArray", name]);
          return -1;
        }
        if (copy_multiarray_to_f32(outArr, &outputs_out[i], err_out) != 0) {
          unseen_coreml_free_outputs(outputs_out, i);
          return -1;
        }
      }
      return 0;
    } @catch (NSException *ex) {
      unseen_coreml_free_outputs(outputs_out, num_outputs);
      set_error(err_out, [NSString stringWithFormat:@"CoreML exception (%@): %@", ex.name, ex.reason]);
      return -1;
    }
  }
}
