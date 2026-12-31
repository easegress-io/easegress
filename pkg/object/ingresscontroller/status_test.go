/*
 * Copyright (c) 2017, The Easegress Authors
 * All rights reserved.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package ingresscontroller

import (
	"context"
	"fmt"
	"testing"
	"time"

	"github.com/megaease/easegress/v2/pkg/logger"
	"github.com/megaease/easegress/v2/pkg/supervisor"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	apicorev1 "k8s.io/api/core/v1"
	apinetv1 "k8s.io/api/networking/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/kubernetes/fake"
	clienttesting "k8s.io/client-go/testing"
)

func init() {
	logger.InitNop()
}

func newTestIngress(namespace, name, class string) *apinetv1.Ingress {
	return &apinetv1.Ingress{
		ObjectMeta: metav1.ObjectMeta{Namespace: namespace, Name: name},
		Spec:       apinetv1.IngressSpec{IngressClassName: &class},
	}
}

func newTestService(ips ...string) *apicorev1.Service {
	svc := &apicorev1.Service{ObjectMeta: metav1.ObjectMeta{Namespace: "gateway", Name: "easegress"}}
	for _, ip := range ips {
		svc.Status.LoadBalancer.Ingress = append(svc.Status.LoadBalancer.Ingress, apicorev1.LoadBalancerIngress{IP: ip})
	}
	return svc
}

func startTestController(t *testing.T, spec *Spec, objects ...runtime.Object) (*IngressController, *fake.Clientset) {
	t.Helper()

	clientset := fake.NewSimpleClientset(objects...)
	client := &k8sClient{clientset: clientset, eventCh: make(chan interface{}, 1)}
	stopCh, err := client.watch(spec.Namespaces, spec.PublishService)
	require.NoError(t, err)
	t.Cleanup(func() { close(stopCh) })

	spec.IngressClass = defaultIngressClass
	return &IngressController{spec: spec, k8sClient: client, stopCh: make(chan struct{})}, clientset
}

// startPublishing publishes the status like run does, but without a signal.
func startPublishing(t *testing.T, ic *IngressController) {
	ic.wg.Add(1)
	go ic.publishStatus(nil, 5*time.Millisecond)
	t.Cleanup(func() {
		close(ic.stopCh)
		ic.wg.Wait()
	})
}

func ingressStatus(t *testing.T, clientset *fake.Clientset, namespace, name string) []apinetv1.IngressLoadBalancerIngress {
	t.Helper()

	ingress, err := clientset.NetworkingV1().Ingresses(namespace).Get(context.Background(), name, metav1.GetOptions{})
	require.NoError(t, err)
	return ingress.Status.LoadBalancer.Ingress
}

func countStatusUpdates(clientset *fake.Clientset) int {
	count := 0
	for _, action := range clientset.Actions() {
		if action.Matches("update", "ingresses/status") {
			count++
		}
	}
	return count
}

// waitWatch must be called before a change that the informer should notice, the
// fake clientset doesn't replay what happens between list and watch.
func waitWatch(t *testing.T, clientset *fake.Clientset, resource, namespace string) {
	t.Helper()
	require.Eventually(t, func() bool {
		for _, action := range clientset.Actions() {
			if action.Matches("watch", resource) && action.GetNamespace() == namespace {
				return true
			}
		}
		return false
	}, 5*time.Second, 5*time.Millisecond)
}

func waitPublishService(t *testing.T, ic *IngressController) {
	t.Helper()
	require.Eventually(t, ic.k8sClient.publishService.hasSynced, 5*time.Second, 5*time.Millisecond)
}

func TestSpecValidate(t *testing.T) {
	const config = `{
		"kind": "IngressController", "name": "ingress",
		"httpServer": {"port": 8080, "keepAlive": true, "keepAliveTimeout": "60s", "maxConnections": 10240, "https": false}%s
	}`

	for name, tc := range map[string]struct {
		options string
		valid   bool
	}{
		"no option":           {``, true},
		"service":             {`, "publishService": "default/easegress"`, true},
		"addresses":           {`, "publishAddresses": ["192.0.2.1", "2001:db8::1", "lb.example.com"]`, true},
		"both":                {`, "publishService": "default/easegress", "publishAddresses": ["192.0.2.1"]`, false},
		"service w/o ns":      {`, "publishService": "easegress"`, false},
		"empty namespace":     {`, "publishService": "/easegress"`, false},
		"empty service name":  {`, "publishService": "default/"`, false},
		"too many separators": {`, "publishService": "a/b/c"`, false},
		"address with port":   {`, "publishAddresses": ["192.0.2.1:80"]`, false},
		"URL":                 {`, "publishAddresses": ["http://lb.example.com"]`, false},
		"empty address":       {`, "publishAddresses": [""]`, false},
	} {
		t.Run(name, func(t *testing.T) {
			_, err := supervisor.NewSpec(fmt.Sprintf(config, tc.options))
			assert.Equal(t, tc.valid, err == nil, "%v", err)
		})
	}
}

func TestIngressStatusFromAddresses(t *testing.T) {
	ic, clientset := startTestController(t,
		&Spec{PublishAddresses: []string{"192.0.2.1", "lb.example.com"}},
		newTestIngress("default", "mine", defaultIngressClass),
		newTestIngress("sales", "mine-too", defaultIngressClass),
		newTestIngress("default", "other", "nginx"),
	)

	require.NoError(t, ic.updateIngressStatus(context.Background()))

	want := []apinetv1.IngressLoadBalancerIngress{{IP: "192.0.2.1"}, {Hostname: "lb.example.com"}}
	assert.Equal(t, want, ingressStatus(t, clientset, "default", "mine"))
	assert.Equal(t, want, ingressStatus(t, clientset, "sales", "mine-too"))
	assert.Empty(t, ingressStatus(t, clientset, "default", "other"))

	// nothing to write once the informer has seen the new status
	require.Eventually(t, func() bool {
		for _, ingress := range ic.k8sClient.getIngresses(defaultIngressClass) {
			if len(ingress.Status.LoadBalancer.Ingress) == 0 {
				return false
			}
		}
		return true
	}, 5*time.Second, 5*time.Millisecond)
	require.NoError(t, ic.updateIngressStatus(context.Background()))
	assert.Equal(t, 2, countStatusUpdates(clientset))
}

func TestIngressStatusDisabled(t *testing.T) {
	ingress := newTestIngress("default", "mine", defaultIngressClass)
	ingress.Status.LoadBalancer.Ingress = []apinetv1.IngressLoadBalancerIngress{{IP: "192.0.2.9"}}
	ic, clientset := startTestController(t, &Spec{}, ingress)

	require.NoError(t, ic.updateIngressStatus(context.Background()))
	assert.Zero(t, countStatusUpdates(clientset))
}

func TestIngressStatusFollowsService(t *testing.T) {
	ctx := context.Background()
	// the service is not in the watched namespaces
	ic, clientset := startTestController(t,
		&Spec{Namespaces: []string{"default"}, PublishService: "gateway/easegress"},
		newTestIngress("default", "mine", defaultIngressClass),
	)
	waitWatch(t, clientset, "services", "gateway")
	startPublishing(t, ic)

	statusBecomes := func(want ...apinetv1.IngressLoadBalancerIngress) {
		t.Helper()
		require.EventuallyWithT(t, func(c *assert.CollectT) {
			ingress, err := clientset.NetworkingV1().Ingresses("default").Get(ctx, "mine", metav1.GetOptions{})
			assert.NoError(c, err)
			assert.Equal(c, want, ingress.Status.LoadBalancer.Ingress)
		}, 5*time.Second, 5*time.Millisecond)
	}

	services := clientset.CoreV1().Services("gateway")
	svc := newTestService("192.0.2.1")
	svc.ResourceVersion = "1"
	_, err := services.Create(ctx, svc, metav1.CreateOptions{})
	require.NoError(t, err)
	statusBecomes(apinetv1.IngressLoadBalancerIngress{IP: "192.0.2.1"})

	svc = newTestService("192.0.2.2")
	svc.ResourceVersion = "2"
	_, err = services.Update(ctx, svc, metav1.UpdateOptions{})
	require.NoError(t, err)
	statusBecomes(apinetv1.IngressLoadBalancerIngress{IP: "192.0.2.2"})

	// the load balancer is gone
	svc = newTestService()
	svc.ResourceVersion = "3"
	_, err = services.Update(ctx, svc, metav1.UpdateOptions{})
	require.NoError(t, err)
	statusBecomes()
}

func TestIngressStatusRestored(t *testing.T) {
	ctx := context.Background()
	ic, clientset := startTestController(t,
		&Spec{PublishAddresses: []string{"192.0.2.1"}},
		newTestIngress("default", "mine", defaultIngressClass),
	)
	waitWatch(t, clientset, "ingresses", metav1.NamespaceAll)
	startPublishing(t, ic)

	published := func() bool {
		ingress, err := clientset.NetworkingV1().Ingresses("default").Get(ctx, "mine", metav1.GetOptions{})
		return err == nil && len(ingress.Status.LoadBalancer.Ingress) == 1 &&
			ingress.Status.LoadBalancer.Ingress[0].IP == "192.0.2.1"
	}
	require.Eventually(t, published, 5*time.Second, 5*time.Millisecond)

	other := newTestIngress("default", "mine", defaultIngressClass)
	other.ResourceVersion = "2"
	other.Status.LoadBalancer.Ingress = addressesToStatus([]string{"192.0.2.9"})
	_, err := clientset.NetworkingV1().Ingresses("default").UpdateStatus(ctx, other, metav1.UpdateOptions{})
	require.NoError(t, err)
	require.Eventually(t, published, 5*time.Second, 5*time.Millisecond)
}

func TestPublishStatusSignalAndClose(t *testing.T) {
	ic, clientset := startTestController(t,
		&Spec{PublishAddresses: []string{"192.0.2.1"}},
		newTestIngress("default", "mine", defaultIngressClass),
	)

	signal := make(chan struct{}, 1)
	signal <- struct{}{}
	ic.wg.Add(1)
	go ic.publishStatus(signal, time.Hour)
	require.Eventually(t, func() bool { return countStatusUpdates(clientset) == 1 }, 5*time.Second, 5*time.Millisecond)

	close(ic.stopCh)
	ic.wg.Wait()

	// a pass in progress stops as well
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	clientset.ClearActions()
	assert.ErrorIs(t, ic.updateIngressStatus(ctx), context.Canceled)
	assert.Zero(t, countStatusUpdates(clientset))
}

func TestIngressStatusKeptWithoutService(t *testing.T) {
	ingress := newTestIngress("default", "mine", defaultIngressClass)
	ingress.Status.LoadBalancer.Ingress = []apinetv1.IngressLoadBalancerIngress{{IP: "192.0.2.1"}}
	ic, clientset := startTestController(t, &Spec{PublishService: "gateway/easegress"}, ingress)
	waitPublishService(t, ic)

	require.NoError(t, ic.updateIngressStatus(context.Background()))
	assert.Zero(t, countStatusUpdates(clientset))
}

func TestIngressStatusUpdateFailure(t *testing.T) {
	ic, clientset := startTestController(t,
		&Spec{PublishAddresses: []string{"192.0.2.1"}},
		newTestIngress("default", "a", defaultIngressClass),
		newTestIngress("default", "b", defaultIngressClass),
	)
	clientset.PrependReactor("update", "ingresses", func(action clienttesting.Action) (bool, runtime.Object, error) {
		obj := action.(clienttesting.UpdateAction).GetObject().(*apinetv1.Ingress)
		return obj.Name == "a", nil, fmt.Errorf("forbidden")
	})

	// one failure doesn't stop the others, and is reported for the retry
	assert.Error(t, ic.updateIngressStatus(context.Background()))
	assert.Empty(t, ingressStatus(t, clientset, "default", "a"))
	assert.NotEmpty(t, ingressStatus(t, clientset, "default", "b"))
}

func TestServiceToStatus(t *testing.T) {
	svc := newTestService("192.0.2.1")
	svc.Status.LoadBalancer.Ingress = append(svc.Status.LoadBalancer.Ingress, apicorev1.LoadBalancerIngress{Hostname: "lb.example.com"})
	svc.Spec.ExternalIPs = []string{"192.0.2.1", "192.0.2.3"}

	assert.Equal(t, []apinetv1.IngressLoadBalancerIngress{
		{IP: "192.0.2.1"}, {Hostname: "lb.example.com"}, {IP: "192.0.2.3"},
	}, serviceToStatus(svc))
}

func TestIsResourceChangedIngress(t *testing.T) {
	oldObj := newTestIngress("default", "mine", defaultIngressClass)
	oldObj.ResourceVersion, oldObj.UID = "1", "1"

	for name, tc := range map[string]struct {
		change func(*apinetv1.Ingress)
		want   bool
	}{
		"status":     {func(i *apinetv1.Ingress) { i.Status.LoadBalancer.Ingress = addressesToStatus([]string{"192.0.2.1"}) }, false},
		"spec":       {func(i *apinetv1.Ingress) { i.Spec.Rules = []apinetv1.IngressRule{{Host: "example.com"}} }, true},
		"annotation": {func(i *apinetv1.Ingress) { i.Annotations = map[string]string{k8sIngressClassAnnotation: "x"} }, true},
		"recreated":  {func(i *apinetv1.Ingress) { i.UID = "2" }, true},
	} {
		t.Run(name, func(t *testing.T) {
			newObj := oldObj.DeepCopy()
			newObj.ResourceVersion = "2"
			tc.change(newObj)
			assert.Equal(t, tc.want, isResourceChanged(oldObj, newObj))
		})
	}
}
