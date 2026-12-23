/*
 * Compatibility wrappers for Linux distribution builds.
 *
 * glibc 2.43 added new symbol versions for a few float math functions.  A
 * binary linked on Ubuntu 26.04 otherwise refuses to start on Ubuntu 24.04
 * even though the functions themselves have existed for decades.  The build
 * links with --wrap for these two names, so callers use these wrappers and
 * the finished package keeps its oldest practicable glibc requirement.
 */
#include <math.h>
#include <xmmintrin.h>

float __wrap_sqrtf(float x) {
    return _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(x)));
}

float __wrap_atan2f(float y, float x) {
    return (float)atan2((double)y, (double)x);
}
