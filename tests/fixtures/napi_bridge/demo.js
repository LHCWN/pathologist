import native from '@ohos.trace_demo';
import * as service from '@ohos.trace_demo';
import { echo as namedEcho } from '@ohos.trace_demo';

export function run() {
    native.echo();
    service.echo();
    namedEcho();
    const loaded = requireNapi('trace_demo');
    loaded.ping();
    requireNapi('trace_demo').ping();
    native.neverPublished();
}
