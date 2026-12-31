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
	"net"
	"slices"
	"strings"
	"time"

	"github.com/megaease/easegress/v2/pkg/logger"
	apicorev1 "k8s.io/api/core/v1"
	apinetv1 "k8s.io/api/networking/v1"
	"k8s.io/apimachinery/pkg/api/equality"
	"k8s.io/apimachinery/pkg/api/errors"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/fields"
	"k8s.io/client-go/informers"
	corelisters "k8s.io/client-go/listers/core/v1"
)

// statusSyncInterval is the interval to retry failed updates, and to restore
// what others have overwritten.
const statusSyncInterval = 10 * time.Second

// publishServiceWatcher watches the service whose addresses are written to the
// status of ingresses. It has its own informer because the service may be out
// of the namespaces the IngressController watches.
type publishServiceWatcher struct {
	namespace string
	name      string
	lister    corelisters.ServiceLister
	hasSynced func() bool
}

// watchPublishService doesn't wait for the informer to sync, so a problem with
// the service never stops ingresses from being served.
func (c *k8sClient) watchPublishService(service string, stopCh <-chan struct{}) *publishServiceWatcher {
	namespace, name, _ := strings.Cut(service, "/")

	factory := informers.NewSharedInformerFactoryWithOptions(c.clientset, resyncPeriod,
		informers.WithNamespace(namespace),
		informers.WithTweakListOptions(func(opts *metav1.ListOptions) {
			opts.FieldSelector = fields.OneTermEqualSelector(metav1.ObjectNameField, name).String()
		}))

	services := factory.Core().V1().Services()
	services.Informer().AddEventHandler(c)
	w := &publishServiceWatcher{
		namespace: namespace,
		name:      name,
		lister:    services.Lister(),
		hasSynced: services.Informer().HasSynced,
	}
	factory.Start(stopCh)
	return w
}

func (c *k8sClient) updateIngressStatus(ctx context.Context, ingress *apinetv1.Ingress, lb []apinetv1.IngressLoadBalancerIngress) error {
	if equality.Semantic.DeepEqual(ingress.Status.LoadBalancer.Ingress, lb) {
		return nil
	}

	ingress = ingress.DeepCopy()
	ingress.Status.LoadBalancer.Ingress = lb

	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()

	_, err := c.clientset.NetworkingV1().Ingresses(ingress.Namespace).UpdateStatus(ctx, ingress, metav1.UpdateOptions{})
	if errors.IsNotFound(err) || errors.IsConflict(err) {
		return nil // the cached ingress is outdated, leave it to the next pass
	}
	return err
}

func addressesToStatus(addresses []string) []apinetv1.IngressLoadBalancerIngress {
	var result []apinetv1.IngressLoadBalancerIngress
	for _, addr := range addresses {
		if net.ParseIP(addr) != nil {
			result = append(result, apinetv1.IngressLoadBalancerIngress{IP: addr})
		} else {
			result = append(result, apinetv1.IngressLoadBalancerIngress{Hostname: addr})
		}
	}
	return result
}

func serviceToStatus(svc *apicorev1.Service) []apinetv1.IngressLoadBalancerIngress {
	var result []apinetv1.IngressLoadBalancerIngress
	for _, lb := range svc.Status.LoadBalancer.Ingress {
		result = append(result, apinetv1.IngressLoadBalancerIngress{IP: lb.IP, Hostname: lb.Hostname})
	}

	// some load balancers set their address in both places
	for _, ip := range svc.Spec.ExternalIPs {
		if !slices.ContainsFunc(result, func(lb apinetv1.IngressLoadBalancerIngress) bool { return lb.IP == ip }) {
			result = append(result, apinetv1.IngressLoadBalancerIngress{IP: ip})
		}
	}
	return result
}

// publishStatus updates the status of ingresses on each signal and at each
// interval, until the controller is closed.
func (ic *IngressController) publishStatus(signal <-chan struct{}, interval time.Duration) {
	defer ic.wg.Done()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	go func() {
		select {
		case <-ic.stopCh:
			cancel()
		case <-ctx.Done():
		}
	}()

	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-signal:
		case <-ticker.C:
		}
		if err := ic.updateIngressStatus(ctx); err != nil && ctx.Err() == nil {
			logger.Errorf("%v", err)
		}
	}
}

// updateIngressStatus writes the addresses of Easegress to the status of all
// ingresses it handles, it does nothing if no address source is configured.
func (ic *IngressController) updateIngressStatus(ctx context.Context) error {
	var lb []apinetv1.IngressLoadBalancerIngress

	if w := ic.k8sClient.publishService; w != nil {
		svc, err := w.lister.Services(w.namespace).Get(w.name)
		if err != nil {
			// keep the current status, there will be an event when the
			// service arrives
			if w.hasSynced() {
				logger.Errorf("failed to get the publish service %s: %v", ic.spec.PublishService, err)
			}
			return nil
		}
		lb = serviceToStatus(svc)
	} else if len(ic.spec.PublishAddresses) > 0 {
		lb = addressesToStatus(ic.spec.PublishAddresses)
	} else {
		return nil
	}

	var firstErr error
	failed := 0
	for _, ingress := range ic.k8sClient.getIngresses(ic.spec.IngressClass) {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if err := ic.k8sClient.updateIngressStatus(ctx, ingress, lb); err != nil {
			if firstErr == nil {
				firstErr = err
			}
			failed++
		}
	}
	if failed > 0 {
		return fmt.Errorf("failed to update status of %d ingresses, the first error is: %w", failed, firstErr)
	}
	return nil
}
