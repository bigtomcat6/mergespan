// SPDX-License-Identifier: AGPL-3.0-only
class a extends Error{constructor(r,t,e,o=null){super(e||`Request failed with status ${r}`),this.name="ApiError",this.status=r,this.code=t||null,this.requestId=o}}class n extends Error{constructor(r="Cannot reach the MergeSpan API"){super(r),this.name="NetworkError"}}export{a as ApiError,n as NetworkError};
