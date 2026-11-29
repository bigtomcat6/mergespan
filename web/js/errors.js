// SPDX-License-Identifier: AGPL-3.0-only
class n extends Error{constructor(r,t,s,o=null){super(s||`Request failed with status ${r}`),this.name="ApiError",this.status=r,this.code=t||null,this.requestId=o}}class a extends Error{constructor(r="Cannot reach the MergeSpan API"){super(r),this.name="NetworkError"}}export{n as ApiError,a as NetworkError};
