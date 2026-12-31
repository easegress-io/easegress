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
	"testing"
	"time"

	"github.com/megaease/easegress/v2/pkg/logger"
	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
	apicorev1 "k8s.io/api/core/v1"
	apinetv1 "k8s.io/api/networking/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/client-go/kubernetes/fake"
)

func init() {
	logger.InitNop()
}

// namespaceObjects returns an ingress and the resources it may refer to, all
// of them are named after the namespace.
func namespaceObjects(namespace string) []runtime.Object {
	class := defaultIngressClass
	meta := metav1.ObjectMeta{Namespace: namespace, Name: namespace}
	return []runtime.Object{
		&apinetv1.Ingress{ObjectMeta: meta, Spec: apinetv1.IngressSpec{IngressClassName: &class}},
		&apicorev1.Service{ObjectMeta: meta},
		&apicorev1.Endpoints{ObjectMeta: meta},
		&apicorev1.Secret{ObjectMeta: meta},
	}
}

func TestWatchNamespaces(t *testing.T) {
	for _, tc := range []struct {
		name       string
		namespaces []string
		want       []string
	}{
		{"all", nil, []string{"apps", "sales", "shop"}},
		{"one", []string{"sales"}, []string{"sales"}},
		{"several", []string{"sales", "apps"}, []string{"sales", "apps"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var objects []runtime.Object
			for _, ns := range []string{"apps", "sales", "shop"} {
				objects = append(objects, namespaceObjects(ns)...)
			}
			client := &k8sClient{
				clientset: fake.NewSimpleClientset(objects...),
				eventCh:   make(chan interface{}, 1),
			}
			stopCh, err := client.watch(tc.namespaces)
			require.NoError(t, err)
			defer close(stopCh)

			var got []string
			for _, ingress := range client.getIngresses(defaultIngressClass) {
				got = append(got, ingress.Namespace)

				service, err := client.getService(ingress.Namespace, ingress.Name)
				require.NoError(t, err)
				assert.NotNil(t, service)

				endpoints, err := client.getEndpoints(ingress.Namespace, ingress.Name)
				require.NoError(t, err)
				assert.NotNil(t, endpoints)

				secret, err := client.getSecret(ingress.Namespace, ingress.Name)
				require.NoError(t, err)
				assert.NotNil(t, secret)
			}
			assert.ElementsMatch(t, tc.want, got)
		})
	}
}

func TestWatchNamespacesEvents(t *testing.T) {
	clientset := fake.NewSimpleClientset()
	client := &k8sClient{clientset: clientset, eventCh: make(chan interface{}, 1)}
	stopCh, err := client.watch([]string{"apps", "sales"})
	require.NoError(t, err)
	defer close(stopCh)

	// the fake clientset loses what is created between list and watch
	require.Eventually(t, func() bool {
		watches := 0
		for _, action := range clientset.Actions() {
			if action.GetVerb() == "watch" {
				watches++
			}
		}
		return watches == 8
	}, 10*time.Second, 5*time.Millisecond)

	for _, ns := range []string{"apps", "sales"} {
		ingress := namespaceObjects(ns)[0].(*apinetv1.Ingress)
		_, err := clientset.NetworkingV1().Ingresses(ns).Create(context.Background(), ingress, metav1.CreateOptions{})
		require.NoError(t, err)

		select {
		case obj := <-client.event():
			assert.Equal(t, ns, obj.(*apinetv1.Ingress).Namespace)
		case <-time.After(10 * time.Second):
			t.Fatalf("no event for the ingress in namespace %s", ns)
		}
	}
}
